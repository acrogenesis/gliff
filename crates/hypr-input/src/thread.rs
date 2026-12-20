use std::collections::BTreeSet;
use std::fs::File;
use std::io::Write;
use std::os::fd::AsFd;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use calloop::channel::{self, Sender};
use nix::sys::memfd::{memfd_create, MFdFlags};
use wayland_client::globals::GlobalListContents;
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::{delegate_noop, Connection, Dispatch, QueueHandle};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

use crate::keymap::KeyState;
use crate::{Axis, Error, EventSink, InputCmd, InputConfig, InputEvent, Result};
use hypr_wl::{now_ms, LoopState, Outputs, Seat};

const KEYMAP_FORMAT_XKB_V1: u32 = 1;

/// How long a keyboard replaced by a keymap change lives on. Destroying it at
/// once, while an input method (fcitx5) may still be handling its last keys,
/// left a stray modifier on those keys.
const RETIRED_KEYBOARD_GRACE: Duration = Duration::from_secs(1);

struct State {
    sink: EventSink,
    conn: Connection,
    outputs: Outputs,
    seat: Seat,
    qh: QueueHandle<State>,
    kb_mgr: ZwpVirtualKeyboardManagerV1,
    seat_proxy: WlSeat,
    keyboard: ZwpVirtualKeyboardV1,
    /// Keyboards replaced by a keymap change, with when, until their grace
    /// period is over.
    retired: Vec<(Instant, ZwpVirtualKeyboardV1)>,
    pointer: ZwlrVirtualPointerV1,
    /// Kept for rebinding: Hyprland stops honouring a bound virtual pointer
    /// once its output changes mode (a headless resize freezes the cursor
    /// for good), while a freshly created binding on the same output works.
    ptr_mgr: ZwlrVirtualPointerManagerV1,
    wl_seat: WlSeat,
    /// The output `pointer` is bound to.
    bound: Option<WlOutput>,
    /// Rebind trigger and motion extent; see [`Binding`].
    binding: Binding,
    keys: KeyState,
    /// True when the client drives key repeat and the virtual keyboard's
    /// keymap has auto-repeat disabled on every key.
    disable_repeat: bool,
    pressed_keys: BTreeSet<u32>,
    pressed_buttons: BTreeSet<u32>,
    quit: bool,
}

/// Tracks the bound output's mode (the rebind trigger) and the
/// extent used for absolute motion. Free of Wayland objects so the
/// SetExtent / wl_output-done ordering can be unit-tested.
struct Binding {
    /// Physical width, height, integer scale and transform, per `wl_output`.
    mode: (i32, i32, i32, u32),
    /// Extent for absolute motion. Owned by the server's `SetExtent`
    /// (fractional-scale aware); a `wl_output` burst must never
    /// overwrite it.
    extent: (u32, u32),
}

impl Binding {
    fn new(mode: (i32, i32, i32, u32), extent: (u32, u32)) -> Self {
        Self { mode, extent }
    }

    /// Record the server-supplied extent, the sole authority for motion.
    fn set_extent(&mut self, width: u32, height: u32) {
        self.extent = (width.max(1), height.max(1));
    }

    /// A `wl_output` burst for the bound output finished with this mode. Returns whether the pointer binding must be re-created; never
    /// touches `extent`.
    fn on_done(&mut self, mode: (i32, i32, i32, u32)) -> bool {
        if mode == self.mode {
            return false;
        }
        self.mode = mode;
        true
    }
}
pub fn spawn(
    cfg: InputConfig,
    sink: EventSink,
    ready_tx: mpsc::Sender<Result<()>>,
) -> Result<(Sender<InputCmd>, std::thread::JoinHandle<()>)> {
    let (tx, rx) = channel::channel::<InputCmd>();
    let join = std::thread::Builder::new()
        .name("hypr-input".into())
        .spawn(move || {
            let mut sink = sink;
            // `run` reports the error through the sink itself; this send only
            // matters when it failed before signalling ready.
            if let Err(e) = run(cfg, &mut sink, rx, ready_tx.clone()) {
                let _ = ready_tx.send(Err(Error::Input(e.to_string())));
            }
        })?;
    Ok((tx, join))
}

fn run(
    cfg: InputConfig,
    sink: &mut EventSink,
    rx: channel::Channel<InputCmd>,
    ready_tx: mpsc::Sender<Result<()>>,
) -> Result<()> {
    let (conn, globals, queue) = hypr_wl::init::<State>(&cfg.target)?;
    let qh = queue.handle();
    let kb_mgr: ZwpVirtualKeyboardManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .map_err(|_| hypr_wl::Error::MissingGlobal("zwp_virtual_keyboard_manager_v1"))?;
    let ptr_mgr: ZwlrVirtualPointerManagerV1 = globals
        .bind(&qh, 2..=2, ())
        .map_err(|_| hypr_wl::Error::MissingGlobal("zwlr_virtual_pointer_manager_v1 v2"))?;
    let outputs = Outputs::bind(&globals, &qh)?;
    let seat = Seat::bind(&globals, &qh)?;

    let keys = KeyState::load(cfg.keymap.as_deref(), cfg.disable_repeat)?;
    let seat_proxy = seat.wl_seat()?.clone();
    let keyboard = kb_mgr.create_virtual_keyboard(&seat_proxy, &qh, ());
    let mut state = State {
        sink: Box::new(|_| {}),
        conn: conn.clone(),
        outputs,
        seat,
        qh: qh.clone(),
        kb_mgr,
        seat_proxy: seat_proxy.clone(),
        keyboard,
        retired: Vec::new(),
        pointer: ptr_mgr.create_virtual_pointer(Some(&seat_proxy), &qh, ()),
        ptr_mgr,
        wl_seat: seat_proxy.clone(),
        bound: None,
        binding: Binding::new((1, 1, 1, 0), (1, 1)),
        keys,
        disable_repeat: cfg.disable_repeat,
        pressed_keys: BTreeSet::new(),
        pressed_buttons: BTreeSet::new(),
        quit: false,
    };
    std::mem::swap(&mut state.sink, sink);
    let result = input_loop(&mut state, conn, queue, rx, ready_tx, &cfg);
    if let Err(e) = &result {
        state.emit(InputEvent::Error(e.to_string()));
    }
    state.release_all();
    state.keyboard.destroy();
    for (_, keyboard) in state.retired.drain(..) {
        keyboard.destroy();
    }
    state.pointer.destroy();
    let _ = state.conn.flush();
    std::mem::swap(&mut state.sink, sink);
    result
}

fn input_loop(
    state: &mut State,
    conn: Connection,
    mut queue: wayland_client::EventQueue<State>,
    rx: channel::Channel<InputCmd>,
    ready_tx: mpsc::Sender<Result<()>>,
    cfg: &InputConfig,
) -> Result<()> {
    queue.roundtrip(state)?;
    queue.roundtrip(state)?;

    let (output, info) = state.outputs.find(&cfg.output)?;
    // Placeholder extent until the server's first SetExtent arrives with the
    // fractional-scale aware size (it is sent at session start).
    let logical = info.logical_size();
    state.binding = Binding::new(
        (info.width, info.height, info.scale, info.transform),
        logical,
    );
    let bound = state.ptr_mgr.create_virtual_pointer_with_output(
        Some(&state.wl_seat),
        Some(&output),
        &state.qh,
        (),
    );
    let old = std::mem::replace(&mut state.pointer, bound);
    old.destroy();
    state.bound = Some(output);
    state.upload_keymap()?;
    tracing::info!(output = %info.name, extent = ?state.binding.extent, "input ready");
    state.emit(InputEvent::Ready);
    let _ = ready_tx.send(Ok(()));
    Ok(hypr_wl::run_loop(conn, queue, rx, state)?)
}

impl State {
    fn emit(&mut self, ev: InputEvent) {
        (self.sink)(ev);
    }

    fn upload_keymap(&mut self) -> Result<()> {
        Self::upload_keymap_to(&self.keyboard, &self.keys.text)
    }

    fn upload_keymap_to(keyboard: &ZwpVirtualKeyboardV1, text: &str) -> Result<()> {
        let fd = memfd_create(c"gliff-keymap", MFdFlags::MFD_CLOEXEC)
            .map_err(|e| Error::Input(format!("memfd: {e}")))?;
        let mut file = File::from(fd);
        file.write_all(text.as_bytes())?;
        file.write_all(&[0])?;
        file.flush()?;
        let size = text.len() as u32 + 1;
        keyboard.keymap(KEYMAP_FORMAT_XKB_V1, file.as_fd(), size);
        Ok(())
    }

    fn destroy_retired_keyboards(&mut self) {
        let now = Instant::now();
        self.retired.retain(|(since, keyboard)| {
            let keep = now.duration_since(*since) < RETIRED_KEYBOARD_GRACE;
            if !keep {
                keyboard.destroy();
            }
            keep
        });
    }

    fn release_all(&mut self) {
        let t = now_ms();
        for code in std::mem::take(&mut self.pressed_keys) {
            self.keyboard.key(t, code, 0);
        }
        self.keys.reset();
        self.keyboard.modifiers(0, 0, 0, 0);
        for b in std::mem::take(&mut self.pressed_buttons) {
            self.pointer.button(t, b, wl_pointer::ButtonState::Released);
        }
        self.pointer.frame();
    }

    /// A `wl_output` burst for the bound output finished. Hyprland (0.56,
    /// and current main) silently stops delivering a bound virtual pointer's
    /// motion after the output's mode changes — the pointer stays frozen
    /// while a freshly created binding on the same output works. Re-bind
    /// whenever the physical mode, scale or transform changed.
    fn on_output_done(&mut self, output: &WlOutput) {
        if self.bound.as_ref() != Some(output) {
            return;
        }
        let Some((_, info)) = self.outputs.list.iter().find(|(o, _)| o == output) else {
            return;
        };
        let mode = (info.width, info.height, info.scale, info.transform);
        // A mode and scale can change together without changing logical size.
        // Keep motion extent with the server, which knows fractional scales.
        if !self.binding.on_done(mode) {
            return;
        }
        let bound = self.ptr_mgr.create_virtual_pointer_with_output(
            Some(&self.wl_seat),
            Some(output),
            &self.qh,
            (),
        );
        let old = std::mem::replace(&mut self.pointer, bound);
        old.destroy();
        // Buttons held across the swap belong to the new device now.
        let t = now_ms();
        for &b in &self.pressed_buttons {
            self.pointer.button(t, b, wl_pointer::ButtonState::Pressed);
        }
        self.pointer.frame();
        let _ = self.conn.flush();
        tracing::info!(
            mode = ?mode,
            extent = ?self.binding.extent,
            "bound output mode changed; virtual pointer re-bound"
        );
    }
}

impl LoopState for State {
    type Cmd = InputCmd;

    fn on_cmd(&mut self, cmd: InputCmd) {
        self.destroy_retired_keyboards();
        let t = now_ms();
        match cmd {
            InputCmd::Key { code, pressed } => {
                if pressed && !self.pressed_keys.insert(code) && self.disable_repeat {
                    // Client-driven repeat: bounce the virtual key directly
                    // without re-running XKB state so held modifiers and locks
                    // stay intact.
                    self.keyboard.key(t, code, 0);
                    self.keyboard.key(t, code, 1);
                } else {
                    if !pressed {
                        self.pressed_keys.remove(&code);
                    }
                    self.keyboard.key(t, code, u32::from(pressed));
                    if let Some((dep, lat, lock, group)) = self.keys.update(code, pressed) {
                        self.keyboard.modifiers(dep, lat, lock, group);
                    }
                }
            }
            InputCmd::Motion { x, y } => {
                let (w, h) = self.binding.extent;
                let xi = x.clamp(0.0, (w.saturating_sub(1)) as f64).round() as u32;
                let yi = y.clamp(0.0, (h.saturating_sub(1)) as f64).round() as u32;
                self.pointer.motion_absolute(t, xi, yi, w, h);
                self.pointer.frame();
            }
            InputCmd::Button { button, pressed } => {
                if pressed {
                    self.pressed_buttons.insert(button);
                } else {
                    self.pressed_buttons.remove(&button);
                }
                let st = if pressed {
                    wl_pointer::ButtonState::Pressed
                } else {
                    wl_pointer::ButtonState::Released
                };
                self.pointer.button(t, button, st);
                self.pointer.frame();
            }
            InputCmd::Axis {
                axis,
                value,
                discrete,
                stop,
            } => {
                let a = match axis {
                    Axis::Vertical => wl_pointer::Axis::VerticalScroll,
                    Axis::Horizontal => wl_pointer::Axis::HorizontalScroll,
                };
                let source = if discrete.is_some() {
                    wl_pointer::AxisSource::Wheel
                } else {
                    wl_pointer::AxisSource::Finger
                };
                if stop {
                    self.pointer.axis_stop(t, a);
                } else if let Some(d) = discrete {
                    self.pointer.axis_discrete(t, a, value, d);
                } else {
                    self.pointer.axis(t, a, value);
                }
                // After the axis, not before: Hyprland starts a fresh event
                // (source wheel) on every `axis` and writes the source into
                // the event of the last axis named, so a source sent first
                // is dropped or lands on the other axis.
                self.pointer.axis_source(source);
                self.pointer.frame();
            }
            InputCmd::SetKeymap(text) if self.keys.matches(&text) => {}
            InputCmd::SetKeymap(text) => match KeyState::compile(&text, self.disable_repeat) {
                Ok(mut ks) => {
                    let (dep, lat, lock, group) =
                        ks.carry_over(&self.keys, self.pressed_keys.iter().copied());
                    // A new keyboard rather than a new keymap on this one: with
                    // an input method active (fcitx5 on Omarchy) Hyprland routes
                    // keys through its keyboard grab, which keeps the first
                    // keymap it saw from a keyboard and so ignores a re-upload.
                    let keyboard =
                        self.kb_mgr
                            .create_virtual_keyboard(&self.seat_proxy, &self.qh, ());
                    if let Err(e) = Self::upload_keymap_to(&keyboard, &ks.text) {
                        keyboard.destroy();
                        self.emit(InputEvent::Error(e.to_string()));
                        return;
                    }
                    // Held keys belong to a Wayland keyboard, not just its
                    // XKB state. Release the retiring device before replaying
                    // them on its replacement, so later key-ups reach their
                    // owner and retirement cannot release a newly held key.
                    for &code in &self.pressed_keys {
                        self.keyboard.key(t, code, 0);
                    }
                    self.keyboard.modifiers(0, 0, 0, 0);
                    let old = std::mem::replace(&mut self.keyboard, keyboard);
                    self.retired.push((Instant::now(), old));
                    self.keys = ks;
                    for &code in &self.pressed_keys {
                        self.keyboard.key(t, code, 1);
                    }
                    self.keyboard.modifiers(dep, lat, lock, group);
                }
                Err(e) => self.emit(InputEvent::Error(e.to_string())),
            },
            InputCmd::SetLocks { caps, num } => {
                let (dep, lat, lock, group) = self.keys.set_locks(caps, num);
                self.keyboard.modifiers(dep, lat, lock, group);
            }
            InputCmd::SetExtent { width, height } => self.binding.set_extent(width, height),
            InputCmd::ReleaseAll => self.release_all(),
            InputCmd::Stop => self.stop(),
        }
        let _ = self.conn.flush();
    }

    fn stop(&mut self) {
        self.quit = true;
    }

    fn stop_requested(&self) -> bool {
        self.quit
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, ()> for State {
    fn event(
        s: &mut Self,
        o: &WlOutput,
        e: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if s.outputs.handle(o, e) {
            s.on_output_done(o);
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        s: &mut Self,
        _: &WlSeat,
        e: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        s.seat.handle(e);
    }
}

delegate_noop!(State: ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ZwpVirtualKeyboardV1);
delegate_noop!(State: ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ZwlrVirtualPointerV1);

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use wayland_client::Proxy;

    struct Registry;
    impl Dispatch<WlRegistry, ()> for Registry {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: wayland_client::protocol::wl_registry::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    // Decode the actual outgoing Wayland requests as (object id, opcode,
    // argument words). No compositor is needed: the socket peer records
    // requests only.
    fn requests(peer: &mut UnixStream) -> Vec<(u32, u32, Vec<u32>)> {
        let mut bytes = Vec::new();
        let mut buf = [0; 4096];
        loop {
            match peer.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("read Wayland requests: {e}"),
            }
        }
        let mut out = Vec::new();
        let mut at = 0;
        while at < bytes.len() {
            let word = |offset| u32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap());
            let header = word(at + 4);
            let size = (header >> 16) as usize;
            assert!(size >= 8 && at + size <= bytes.len());
            let args = (at + 8..at + size).step_by(4).map(word).collect();
            out.push((word(at), header & 0xffff, args));
            at += size;
        }
        out
    }

    // Key requests (opcode 1) as (keyboard id, key, pressed).
    fn key_requests(peer: &mut UnixStream) -> Vec<(u32, u32, bool)> {
        requests(peer)
            .into_iter()
            .filter(|(_, op, args)| *op == 1 && args.len() == 3)
            .map(|(id, _, args)| (id, args[1], args[2] != 0))
            .collect()
    }

    // An input state talking to a socket peer instead of a compositor.
    fn fake_state() -> (State, UnixStream, Connection) {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let conn = Connection::from_socket(socket).unwrap();
        let registry_queue = conn.new_event_queue::<Registry>();
        let registry = conn.display().get_registry(&registry_queue.handle(), ());
        let queue = conn.new_event_queue::<State>();
        let qh = queue.handle();
        let kb_mgr: ZwpVirtualKeyboardManagerV1 = registry.bind(1, 1, &qh, ());
        let seat_proxy: WlSeat = registry.bind(2, 1, &qh, ());
        let ptr_mgr: ZwlrVirtualPointerManagerV1 = registry.bind(3, 2, &qh, ());
        let keyboard = kb_mgr.create_virtual_keyboard(&seat_proxy, &qh, ());
        let mut state = State {
            sink: Box::new(|_| {}),
            conn: conn.clone(),
            outputs: Outputs::default(),
            seat: Seat::default(),
            qh: qh.clone(),
            kb_mgr,
            seat_proxy: seat_proxy.clone(),
            keyboard,
            retired: Vec::new(),
            pointer: ptr_mgr.create_virtual_pointer(Some(&seat_proxy), &qh, ()),
            keys: KeyState::default_us().unwrap(),
            disable_repeat: false,
            pressed_keys: BTreeSet::new(),
            pressed_buttons: BTreeSet::new(),
            ptr_mgr,
            wl_seat: seat_proxy.clone(),
            bound: None,
            binding: Binding::new((1, 1, 1, 0), (1, 1)),
            quit: false,
        };
        state.upload_keymap().unwrap();
        conn.flush().unwrap();
        requests(&mut peer);
        (state, peer, conn)
    }

    #[test]
    fn held_keys_move_to_the_replacement_keyboard() {
        let (mut state, mut peer, conn) = fake_state();
        let old_id = state.keyboard.id().protocol_id();
        state.on_cmd(InputCmd::Key {
            code: 42,
            pressed: true,
        });
        state.on_cmd(InputCmd::Key {
            code: 16,
            pressed: true,
        });
        key_requests(&mut peer);
        let text = crate::keymap_from_names(&crate::KeymapNames {
            layout: "fr".into(),
            ..Default::default()
        })
        .unwrap();
        state.on_cmd(InputCmd::SetKeymap(text));
        let new_id = state.keyboard.id().protocol_id();
        assert_ne!(old_id, new_id);
        assert_eq!(
            key_requests(&mut peer),
            vec![
                (old_id, 16, false),
                (old_id, 42, false),
                (new_id, 16, true),
                (new_id, 42, true),
            ]
        );
        state.on_cmd(InputCmd::Key {
            code: 16,
            pressed: false,
        });
        state.on_cmd(InputCmd::Key {
            code: 42,
            pressed: false,
        });
        assert_eq!(
            key_requests(&mut peer),
            vec![(new_id, 16, false), (new_id, 42, false)]
        );
        state.retired[0].0 -= RETIRED_KEYBOARD_GRACE;
        state.destroy_retired_keyboards();
        conn.flush().unwrap();
        assert!(key_requests(&mut peer).is_empty());
        assert!(state.retired.is_empty());
    }

    // Hyprland starts a fresh axis event on every `axis` and writes the
    // source into the last axis named, so the source must follow the axis.
    #[test]
    fn axis_source_follows_the_axis() {
        const AXIS: u32 = 3;
        const FRAME: u32 = 4;
        const SOURCE: u32 = 5;
        const STOP: u32 = 6;
        const DISCRETE: u32 = 7;
        let (mut state, mut peer, conn) = fake_state();
        let pointer = state.pointer.id().protocol_id();
        for (axis, discrete, stop, first) in [
            (Axis::Vertical, None, false, AXIS),
            (Axis::Horizontal, Some(1), false, DISCRETE),
            (Axis::Vertical, None, true, STOP),
        ] {
            state.on_cmd(InputCmd::Axis {
                axis,
                value: 1.0,
                discrete,
                stop,
            });
            conn.flush().unwrap();
            let ops: Vec<u32> = requests(&mut peer)
                .into_iter()
                .filter(|(id, ..)| *id == pointer)
                .map(|(_, op, _)| op)
                .collect();
            assert_eq!(ops, [first, SOURCE, FRAME]);
        }
    }

    // 2560x1440 at scale 1.25 has a logical size of 2048x1152, which only
    // the server knows: wl_output.scale is an integer and reports something
    // else (2560x1440 for scale 1, 1280x720 for scale 2).
    const SERVER: (u32, u32) = (2048, 1152);

    #[test]
    fn server_extent_survives_a_late_wl_output_done() {
        let mut b = Binding::new((2560, 1440, 1, 0), (2560, 1440));
        b.set_extent(SERVER.0, SERVER.1);
        assert!(b.on_done((1280, 720, 1, 0)));
        assert_eq!(b.extent, SERVER);
    }

    #[test]
    fn server_extent_after_an_early_wl_output_done_wins() {
        let mut b = Binding::new((2560, 1440, 1, 0), (2560, 1440));
        assert!(b.on_done((1280, 720, 1, 0)));
        b.set_extent(SERVER.0, SERVER.1);
        assert_eq!(b.extent, SERVER);
    }

    #[test]
    fn unchanged_mode_does_not_rebind() {
        let mut b = Binding::new((2560, 1440, 1, 0), (2560, 1440));
        assert!(!b.on_done((2560, 1440, 1, 0)));
    }

    #[test]
    fn extent_is_never_empty() {
        let mut b = Binding::new((4, 4, 1, 0), (4, 4));
        b.set_extent(0, 0);
        assert_eq!(b.extent, (1, 1));
    }
    #[test]
    fn mode_changes_rebind_even_when_logical_size_is_unchanged() {
        let mut b = Binding::new((1280, 720, 1, 0), (1280, 720));
        assert!(b.on_done((2560, 1440, 2, 0)));
        assert_eq!(b.extent, (1280, 720));
        assert!(!b.on_done((2560, 1440, 2, 0)));
        assert!(b.on_done((2560, 1440, 2, 2)));
        assert!(b.on_done((2560, 1440, 1, 2)));
    }

    #[test]
    fn client_driven_repeat_bounces_held_key_without_touching_xkb_locks() {
        let (mut state, mut peer, _conn) = fake_state();
        state.disable_repeat = true;
        let id = state.keyboard.id().protocol_id();
        const KEY_CAPSLOCK: u32 = 58;
        state.on_cmd(InputCmd::Key {
            code: KEY_CAPSLOCK,
            pressed: true,
        });
        state.on_cmd(InputCmd::Key {
            code: KEY_CAPSLOCK,
            pressed: true,
        });
        state.on_cmd(InputCmd::Key {
            code: KEY_CAPSLOCK,
            pressed: false,
        });
        let reqs = requests(&mut peer);
        let keys: Vec<_> = reqs
            .iter()
            .filter(|(_, op, args)| *op == 1 && args.len() == 3)
            .map(|(obj, _, args)| (*obj, args[1], args[2] != 0))
            .collect();
        assert_eq!(
            keys,
            vec![
                (id, KEY_CAPSLOCK, true),
                (id, KEY_CAPSLOCK, false),
                (id, KEY_CAPSLOCK, true),
                (id, KEY_CAPSLOCK, false),
            ]
        );
        // Caps Lock toggled on once (press: depressed+locked, release: locked)
        // and was not toggled back off by the synthetic repeat.
        let caps = 1
            << state
                .keys
                .keymap
                .mod_get_index(xkbcommon::xkb::MOD_NAME_CAPS);
        let mods: Vec<_> = reqs
            .iter()
            .filter(|(obj, op, args)| *obj == id && *op == 2 && args.len() == 4)
            .map(|(_, _, args)| (args[0], args[2]))
            .collect();
        assert_eq!(mods, vec![(caps, caps), (0, caps)]);
    }

    #[test]
    fn set_keymap_strips_repeat_and_skips_unchanged_raw_keymap() {
        let (mut state, mut peer, _conn) = fake_state();
        state.disable_repeat = true;
        let text = crate::keymap_from_names(&crate::KeymapNames {
            layout: "fr".into(),
            ..Default::default()
        })
        .unwrap();
        state.on_cmd(InputCmd::SetKeymap(text.clone()));
        let replaced_id = state.keyboard.id().protocol_id();
        assert!(!state
            .keys
            .keymap
            .key_repeats(xkbcommon::xkb::Keycode::new(39)));
        // Sending the identical raw keymap again must be a no-op.
        requests(&mut peer);
        state.on_cmd(InputCmd::SetKeymap(text));
        assert_eq!(state.keyboard.id().protocol_id(), replaced_id);
        assert!(requests(&mut peer).is_empty());
    }
}
