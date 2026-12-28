use std::time::{Duration, Instant};

use cpui::{Ui, Window};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_keyboard::{self, WlKeyboard},
        wl_registry::WlRegistry,
        wl_seat::{self, WlSeat},
    },
};
use wayland_protocols::xdg::activation::v1::client::{
    xdg_activation_token_v1::{self, XdgActivationTokenV1},
    xdg_activation_v1::XdgActivationV1,
};

pub(crate) struct Activation {
    target: Window,
    queue: EventQueue<Events>,
    events: Events,
    deadline: Instant,
}

struct Events {
    source: u32,
    activation: XdgActivationV1,
    seat: WlSeat,
    keyboard: Option<WlKeyboard>,
    request: Option<XdgActivationTokenV1>,
    token: Option<String>,
}

impl Activation {
    pub(crate) fn request(ui: &Ui<'_>, target: Window) -> Option<Self> {
        let (connection, source) = crate::surface::wayland_window(ui).ok()?;
        let (globals, queue) = registry_queue_init::<Events>(&connection).ok()?;
        let qh = queue.handle();
        let Ok(activation) = globals.bind::<XdgActivationV1, _, _>(&qh, 1..=1, ()) else {
            globals.destroy();
            return None;
        };
        let seat = globals.bind(&qh, 5..=5, ());
        globals.destroy();
        let Ok(seat) = seat else {
            activation.destroy();
            return None;
        };
        let events = Events {
            source: source.id().protocol_id(),
            activation,
            seat,
            keyboard: None,
            request: None,
            token: None,
        };
        let pending = Self {
            target,
            queue,
            events,
            deadline: Instant::now() + Duration::from_millis(300),
        };
        pending.queue.flush().ok()?;
        Some(pending)
    }

    pub(crate) fn poll(&mut self, ui: &mut Ui<'_>) -> Option<(Window, Option<String>)> {
        if self.queue.dispatch_pending(&mut self.events).is_ok()
            && self.events.token.is_none()
            && Instant::now() < self.deadline
            && self.queue.flush().is_ok()
        {
            ui.request_repaint_after(Duration::from_millis(8));
            return None;
        }
        Some((self.target, self.events.token.take()))
    }
}

impl Drop for Activation {
    fn drop(&mut self) {
        if let Some(request) = self.events.request.take() {
            request.destroy();
        }
        if let Some(keyboard) = self.events.keyboard.take() {
            keyboard.release();
        }
        self.events.seat.release();
        self.events.activation.destroy();
        let _ = self.queue.flush();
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
            && caps.contains(wl_seat::Capability::Keyboard)
            && state.keyboard.is_none()
        {
            state.keyboard = Some(seat.get_keyboard(qh, ()));
        }
    }
}

impl Dispatch<WlKeyboard, ()> for Events {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        // CPUI doesn't expose input serials. A new keyboard receives an Enter
        // serial for the focused surface, also valid for xdg-activation.
        if let wl_keyboard::Event::Enter {
            serial, surface, ..
        } = event
            && surface.id().protocol_id() == state.source
            && state.request.is_none()
        {
            let token = state.activation.get_activation_token(qh, ());
            token.set_serial(serial, &state.seat);
            token.set_surface(&surface);
            token.commit();
            state.request = Some(token);
        }
    }
}

impl Dispatch<XdgActivationTokenV1, ()> for Events {
    fn event(
        state: &mut Self,
        _: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            state.token = Some(token);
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

delegate_noop!(Events: XdgActivationV1);
