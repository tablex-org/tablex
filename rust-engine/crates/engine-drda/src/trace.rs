//! Frame trace for debugging the unit and live tests of this crate: set `TRACE` and every frame is
//! printed as hex. Compiled only in tests; the chain that carries the password is never printed.
use crate::dss::Dss;
use crate::ddm::objects;
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) static TRACE: AtomicBool = AtomicBool::new(false);

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join("")
}

pub(crate) fn trace_send(b: &[u8]) {
    if !TRACE.load(Ordering::Relaxed) || b.windows(2).any(|w| w == [0x10, 0x6E]) {
        return;
    }
    eprintln!("SEND {}", hex(&b[..b.len().min(600)]));
}

pub(crate) fn trace_recv(d: &Dss) {
    if !TRACE.load(Ordering::Relaxed) {
        return;
    }
    eprintln!("RECV DSS ty={} chained={} same={} corr={} len={}", d.ty, d.chained, d.same_correlator, d.correlator, d.payload.len());
    for o in objects(&d.payload) {
        match o {
            Ok(o) => eprintln!("  x{:04X} [{}] {}", o.codepoint, o.data.len(), hex(&o.data[..o.data.len().min(1500)])),
            Err(e) => eprintln!("   ERR {e}"),
        }
    }
}
