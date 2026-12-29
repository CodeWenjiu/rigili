use std::{io::ErrorKind, marker::PhantomData, rc::Rc};

use cpui::raw_window_handle::{
    HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use rigili_player::Player;
use wayland_backend::client::{Backend, ObjectId, WaylandError};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_compositor::WlCompositor,
        wl_keyboard::{self, WlKeyboard},
        wl_region::WlRegion,
        wl_registry::WlRegistry,
        wl_seat::{self, WlSeat},
        wl_subcompositor::WlSubcompositor,
        wl_subsurface::WlSubsurface,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use crate::{
    cursor::Cursor,
    danmaku::{Renderer, Scene},
    native::WaylandOutput,
    preferences::Style,
};

/// Bound to one CPUI window and player. Disable on the UI thread before closing
/// the window or exiting the event loop, not in the app's eventual destructor.
pub(crate) struct Surface {
    active: Option<Active>,
    _ui_thread: PhantomData<Rc<()>>,
}

struct Active {
    // The output borrows the child wl_surface, so it must drop first.
    output: WaylandOutput,
    child: Child,
    bounds: Option<(i32, i32, i32, i32)>,
    has_frame: bool,
}

struct Overlay {
    connection: Connection,
    renderer: Option<Renderer>,
    surface: WlSurface,
    subsurface: WlSubsurface,
    viewport: WpViewport,
}

impl Overlay {
    fn prepare(&mut self, start: bool) -> Result<bool, String> {
        if start && self.renderer.is_none() {
            self.renderer = Some(Renderer::new(
                self.connection.clone(),
                self.surface.clone(),
                self.viewport.clone(),
            )?);
        }
        self.renderer.as_mut().map_or(Ok(false), Renderer::ready)
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.renderer.take();
        self.viewport.destroy();
        self.subsurface.destroy();
        self.surface.destroy();
    }
}

struct Child {
    overlay: Option<Overlay>,
    surface: WlSurface,
    subsurface: WlSubsurface,
    viewport: WpViewport,
    queue: EventQueue<Events>,
    events: Events,
}

pub(crate) fn wayland_window(ui: &cpui::Ui<'_>) -> Result<(Connection, WlSurface), String> {
    let display = ui.display_handle().map_err(|error| error.to_string())?;
    let window = ui.window_handle().map_err(|error| error.to_string())?;
    let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(window)) =
        (display.as_raw(), window.as_raw())
    else {
        return Err("native video requires a Wayland window".into());
    };

    let display = display.display.as_ptr();
    // SAFETY: CPUI owns the display. Both the video bridge and pending focus
    // requests are dropped on the UI thread before closing their windows.
    let backend = unsafe { Backend::from_foreign_display(display.cast()) };
    let connection = Connection::from_backend(backend);
    // SAFETY: both handles came from this draw's live window. The callers use
    // the parent only during this draw.
    let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), window.surface.as_ptr().cast()) }
        .map_err(|error| format!("invalid CPUI wl_surface: {error}"))?;
    let parent = WlSurface::from_id(&connection, id)
        .map_err(|error| format!("invalid CPUI surface id: {error}"))?;
    Ok((connection, parent))
}

impl Surface {
    pub(crate) fn new(
        ui: &cpui::Ui<'_>,
        player: &Player,
        cursor: &mut Option<Cursor>,
    ) -> Result<Self, String> {
        let (connection, parent) = wayland_window(ui).inspect_err(|_| {
            if cursor.is_none() {
                *cursor = Cursor::x11(ui);
            }
        })?;
        let (globals, queue) = registry_queue_init::<Events>(&connection)
            .map_err(|error| format!("Wayland registry: {error}"))?;
        if cursor.is_none() {
            *cursor = Cursor::wayland(&connection, &globals, &parent, ui.scale_factor());
        }
        let child = Child::new(&connection, &parent, &globals, queue);
        globals.destroy();
        let child = child?;
        let output = WaylandOutput::new(connection, child.surface.clone())?;
        child.flush()?;
        player.set_hdr_capabilities(output.hdr_capabilities());
        player.set_native_output(true);
        Ok(Self {
            active: Some(Active {
                output,
                child,
                bounds: None,
                has_frame: false,
            }),
            _ui_thread: PhantomData,
        })
    }

    pub(crate) fn prepare_danmaku(&mut self, start: bool) -> bool {
        let Some(active) = &mut self.active else {
            return false;
        };
        let layer = &mut active.child.overlay;
        let Some(overlay) = layer else { return false };
        match overlay.prepare(start) {
            Ok(ready) => ready,
            Err(error) => {
                rigili_monitor::monitor!("danmaku", "using software overlay: {error}");
                layer.take();
                false
            }
        }
    }

    pub(crate) fn danmaku_renderer(&self) -> Option<&Renderer> {
        self.active
            .as_ref()?
            .child
            .overlay
            .as_ref()?
            .renderer
            .as_ref()
    }

    pub(crate) fn sync_danmaku(&mut self, scene: Option<&Scene>, scale: f32, style: &Style) {
        let Some(active) = &mut self.active else {
            return;
        };
        let Some(renderer) = active
            .child
            .overlay
            .as_mut()
            .and_then(|o| o.renderer.as_mut())
        else {
            return;
        };
        if let Some(scene) = scene {
            renderer.sync(scene, style, scale);
        } else {
            renderer.clear();
        }
    }

    pub(crate) fn right_down(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.child.events.right)
    }

    pub(crate) fn has_frame(&self) -> bool {
        self.active.as_ref().is_some_and(|active| active.has_frame)
    }

    pub(crate) fn like_down(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.child.events.like)
    }

    /// Pump releases even without a new frame. An error switches back to software.
    pub(crate) fn present(
        &mut self,
        player: &Player,
        rect: (f32, f32, f32, f32),
    ) -> Result<(), String> {
        let active = self.active.as_mut().ok_or("native video is disabled")?;
        let result = active.present(player, rect);
        if result.is_err() {
            self.disable(player);
        }
        result
    }

    pub(crate) fn disable(&mut self, player: &Player) {
        let Some(active) = self.active.take() else {
            return;
        };
        drop(active);
        player.set_native_output(false);
        player.set_hdr_capabilities(Default::default());
        player.redraw();
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.child.overlay.take();
        self.unmap();
    }
}

impl Active {
    fn unmap(&mut self) {
        self.has_frame = false;
        if let Some(renderer) = self
            .child
            .overlay
            .as_mut()
            .and_then(|o| o.renderer.as_mut())
        {
            renderer.clear();
        }
        if self.bounds.take().is_some() {
            self.child.surface.attach(None, 0, 0);
            self.output.commit();
        }
    }

    fn present(&mut self, player: &Player, rect: (f32, f32, f32, f32)) -> Result<(), String> {
        self.child
            .queue
            .dispatch_pending(&mut self.child.events)
            .map_err(|error| format!("Wayland subsurface dispatch: {error}"))?;
        for buffer in self.output.poll()? {
            player.native_frame_released(buffer);
        }
        if player.native_output_failed() {
            return Err("the renderer cannot export GPU frames".into());
        }

        let (x, y, w, h) = rect;
        if ![x, y, w, h].into_iter().all(f32::is_finite) {
            return Err("invalid video bounds".into());
        }
        let frames = player.take_native_frames();
        if w <= 0.0 || h <= 0.0 {
            self.unmap();
            for frame in frames {
                player.native_frame_released(frame.buffer_id());
            }
            return self.child.flush();
        }

        let x = x.round() as i32;
        let y = y.round() as i32;
        let width = (w.round() as i32).max(1);
        let height = (h.round() as i32).max(1);
        let bounds = (x, y, width, height);
        let previous = self.bounds.replace(bounds);
        if previous != Some(bounds) {
            // Position is latched by CPUI's next parent commit, even in desync mode.
            self.child.subsurface.set_position(x, y);
            self.child.viewport.set_destination(width, height);
            if let Some(overlay) = &self.child.overlay {
                overlay.subsurface.set_position(x, y);
            }
        }

        if let Some((latest, skipped)) = frames.split_last() {
            for frame in skipped {
                player.native_frame_released(frame.buffer_id());
            }
            if let Err(error) = self.output.present(latest) {
                player.native_frame_released(latest.buffer_id());
                return Err(error);
            }
            self.has_frame = true;
        } else if previous != Some(bounds) {
            self.output.commit();
            if previous.is_none() {
                player.redraw();
            }
        }
        self.child.flush()
    }
}

impl Child {
    fn new(
        connection: &Connection,
        parent: &WlSurface,
        globals: &GlobalList,
        queue: EventQueue<Events>,
    ) -> Result<Self, String> {
        let qh = queue.handle();
        let compositor: WlCompositor = globals
            .bind(&qh, 1..=6, ())
            .map_err(|error| format!("wl_compositor unavailable: {error}"))?;
        let subcompositor: WlSubcompositor = globals
            .bind(&qh, 1..=1, ())
            .map_err(|error| format!("wl_subcompositor unavailable: {error}"))?;
        let viewporter: WpViewporter = globals.bind(&qh, 1..=1, ()).map_err(|error| {
            subcompositor.destroy();
            format!("wp_viewporter unavailable: {error}")
        })?;
        let seat = globals.bind::<WlSeat, Events, _>(&qh, 5..=5, ()).ok();

        let surface = compositor.create_surface(&qh, ());
        let subsurface = subcompositor.get_subsurface(&surface, parent, &qh, ());
        subsurface.place_below(parent);
        subsurface.set_desync();
        let viewport = viewporter.get_viewport(&surface, &qh, ());

        // Both siblings stay below the controls and subtitles painted by CPUI.
        let overlay_surface = compositor.create_surface(&qh, ());
        let overlay_subsurface = subcompositor.get_subsurface(&overlay_surface, parent, &qh, ());
        overlay_subsurface.place_above(&surface);
        overlay_subsurface.set_desync();
        let empty = compositor.create_region(&qh, ());
        for layer in [&surface, &overlay_surface] {
            layer.set_input_region(Some(&empty));
            layer.commit();
        }
        empty.destroy();
        let overlay = Overlay {
            connection: connection.clone(),
            renderer: None,
            viewport: viewporter.get_viewport(&overlay_surface, &qh, ()),
            surface: overlay_surface,
            subsurface: overlay_subsurface,
        };
        subcompositor.destroy();
        viewporter.destroy();
        Ok(Self {
            overlay: Some(overlay),
            surface,
            subsurface,
            viewport,
            queue,
            events: Events {
                seat,
                parent: parent.id().protocol_id(),
                keyboard: None,
                focused: false,
                right: false,
                like: false,
            },
        })
    }

    fn flush(&self) -> Result<(), String> {
        match self.queue.flush() {
            Ok(()) => Ok(()),
            Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => Ok(()),
            Err(error) => Err(format!("Wayland flush: {error}")),
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.overlay.take();
        self.events.release_keyboard();
        if let Some(seat) = self.events.seat.take() {
            seat.release();
        }
        self.viewport.destroy();
        self.subsurface.destroy();
        self.surface.destroy();
        let _ = self.queue.flush();
    }
}

struct Events {
    seat: Option<WlSeat>,
    parent: u32,
    keyboard: Option<WlKeyboard>,
    focused: bool,
    right: bool,
    like: bool,
}

impl Events {
    fn focus(&mut self, focused: bool) {
        self.focused = focused;
        self.right = false;
        self.like = false;
    }

    fn release_keyboard(&mut self) {
        self.focus(false);
        if let Some(keyboard) = self.keyboard.take() {
            keyboard.release();
        }
    }
}

impl Dispatch<WlSeat, ()> for Events {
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
            if !caps.contains(wl_seat::Capability::Keyboard) {
                state.release_keyboard();
            } else if state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

// CPUI 0.4.3 initiates shortcuts but exposes no key releases. Use the focused
// window's seat only to determine how long a shortcut remains held.
impl Dispatch<WlKeyboard, ()> for Events {
    fn event(
        state: &mut Self,
        keyboard: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        const KEY_RIGHT: u32 = 106;
        const KEY_U: u32 = 22;
        if state.keyboard.as_ref() != Some(keyboard) {
            return;
        }
        match event {
            wl_keyboard::Event::Enter { surface, .. } => {
                state.focus(surface.id().protocol_id() == state.parent);
            }
            wl_keyboard::Event::Leave { .. } => state.focus(false),
            wl_keyboard::Event::Key {
                key, state: value, ..
            } if state.focused => {
                let pressed = value == WEnum::Value(wl_keyboard::KeyState::Pressed);
                match key {
                    KEY_RIGHT => state.right = pressed,
                    KEY_U => state.like = pressed,
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Events {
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

delegate_noop!(Events: WlCompositor);
delegate_noop!(Events: WlRegion);
delegate_noop!(Events: WlSubcompositor);
delegate_noop!(Events: WlSubsurface);
delegate_noop!(Events: ignore WlSurface);
delegate_noop!(Events: WpViewporter);
delegate_noop!(Events: WpViewport);
