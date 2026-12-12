//! vclick: pointer input into a wlroots compositor (the headless sway of
//! `scripts/gui-test.sh`) through a virtual pointer.
//! Usage: vclick W H  click X Y [COUNT] | drag X Y X2 Y2 | move X Y | scroll X Y DY
//! (several steps separated by `,`). W H: output size in pixels.
use std::time::Duration;
use wayland_client::protocol::{wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 as Mgr,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1 as Ptr,
};

#[derive(Default)]
struct S {
    seat: Option<wl_seat::WlSeat>,
    mgr: Option<Mgr>,
}
impl Dispatch<wl_registry::WlRegistry, ()> for S {
    fn event(
        s: &mut Self,
        r: &wl_registry::WlRegistry,
        e: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = e
        {
            match interface.as_str() {
                "wl_seat" => s.seat = Some(r.bind(name, version.min(7), qh, ())),
                "zwlr_virtual_pointer_manager_v1" => {
                    s.mgr = Some(r.bind(name, version.min(2), qh, ()))
                }
                _ => {}
            }
        }
    }
}
delegate_noop!(S: ignore wl_seat::WlSeat);
delegate_noop!(S: Mgr);
delegate_noop!(S: Ptr);

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (w, h): (u32, u32) = (a[0].parse().unwrap(), a[1].parse().unwrap());
    let conn = Connection::connect_to_env().unwrap();
    let mut q = conn.new_event_queue();
    let qh = q.handle();
    conn.display().get_registry(&qh, ());
    let mut s = S::default();
    q.roundtrip(&mut s).unwrap();
    let p = s
        .mgr
        .as_ref()
        .expect("no virtual pointer")
        .create_virtual_pointer(s.seat.as_ref(), &qh, ());
    q.roundtrip(&mut s).unwrap();
    let mut t = 0u32;
    let tick = |q: &mut wayland_client::EventQueue<S>, s: &mut S, ms: u64| {
        p.frame();
        q.roundtrip(s).unwrap();
        std::thread::sleep(Duration::from_millis(ms));
    };
    let mv = |p: &Ptr, t: &mut u32, x: u32, y: u32| {
        *t += 10;
        p.motion_absolute(*t, x, y, w, h);
    };
    let btn = |p: &Ptr, t: &mut u32, down: bool| {
        *t += 10;
        p.button(
            *t,
            0x110,
            if down {
                wl_pointer::ButtonState::Pressed
            } else {
                wl_pointer::ButtonState::Released
            },
        );
    };
    for step in a[2..].join(" ").split(',') {
        let v: Vec<&str> = step.split_whitespace().collect();
        let n = |i: usize| v[i].parse::<u32>().unwrap();
        match v[0] {
            "click" => {
                let count = if v.len() > 3 { n(3) } else { 1 };
                mv(&p, &mut t, n(1), n(2));
                tick(&mut q, &mut s, 60);
                for _ in 0..count {
                    btn(&p, &mut t, true);
                    tick(&mut q, &mut s, 30);
                    btn(&p, &mut t, false);
                    tick(&mut q, &mut s, 60);
                }
            }
            "drag" => {
                mv(&p, &mut t, n(1), n(2));
                tick(&mut q, &mut s, 60);
                btn(&p, &mut t, true);
                tick(&mut q, &mut s, 80);
                for i in 1..=10 {
                    let (x, y) = (
                        n(1) as i64 + (n(3) as i64 - n(1) as i64) * i / 10,
                        n(2) as i64 + (n(4) as i64 - n(2) as i64) * i / 10,
                    );
                    mv(&p, &mut t, x as u32, y as u32);
                    tick(&mut q, &mut s, 30);
                }
                btn(&p, &mut t, false);
                tick(&mut q, &mut s, 60);
            }
            "move" => {
                mv(&p, &mut t, n(1), n(2));
                tick(&mut q, &mut s, 60);
            }
            "scroll" => {
                mv(&p, &mut t, n(1), n(2));
                tick(&mut q, &mut s, 30);
                let dy: f64 = v[3].parse().unwrap();
                t += 10;
                p.axis(t, wl_pointer::Axis::VerticalScroll, dy * 15.0);
                tick(&mut q, &mut s, 60);
            }
            other => panic!("unknown step {other}"),
        }
    }
}
