//! Follow open calls from the stand-in through a guided run and out on the host wire.

use serde_json::{json, value::to_raw_value};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::VecDeque;
use std::time::Duration;
use tear_mbt_core::{run_guided, GuidedConfig};
use tear_protocol::{
    decode_request, encode_reply, HeaderValue, Limits, OpenCall, Reply, ReplyOutcome, Request,
};
use tear_run::{HostLink, LinkHost};

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static COUNTER: Counting = Counting;
struct Counting;

// SAFETY: All operations forward the original pointer, layout and size to System.
// The thread-local counter is const-initialized and wraps on overflow.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get().wrapping_add(1)));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get().wrapping_add(1)));
        unsafe { System.realloc(ptr, layout, size) }
    }
}

struct OneStep {
    calls: VecDeque<Vec<OpenCall>>,
    reply: Vec<u8>,
    seen: Vec<(&'static str, Vec<OpenCall>)>,
}

impl HostLink for OneStep {
    fn start(&mut self, _: u64, _: Option<&str>) -> Result<(), String> {
        Ok(())
    }

    fn send(&mut self, line: &[u8]) -> Result<(), String> {
        // Exclude the receiving end: decoding the wire has to allocate every header value.
        let before = ALLOCATIONS.get();
        let (id, request) = decode_request(line, Limits::default()).unwrap();
        let mut reply = Reply::quiet(id);
        let op = request.op();
        match request {
            Request::Describe => {
                let tests =
                    json!({"tests": [{"id": "one", "hosts": ["app"], "services": ["svc"]}]});
                reply.outcome = ReplyOutcome::Result(to_raw_value(&tests).unwrap());
            }
            Request::Choices { calls, .. } => {
                let choices = if self.calls.is_empty() {
                    json!([])
                } else {
                    json!([{"action": {"kind": "go"}}])
                };
                reply.outcome =
                    ReplyOutcome::Result(to_raw_value(&json!({"choices": choices})).unwrap());
                self.seen.push((op, calls));
            }
            Request::Reply { calls, .. } | Request::Check { calls, .. } => {
                self.seen.push((op, calls))
            }
            _ => {}
        }
        self.reply = encode_reply(&reply).unwrap();
        ALLOCATIONS.set(before);
        Ok(())
    }

    fn recv(&mut self, _: Duration) -> Result<Vec<u8>, String> {
        Ok(std::mem::take(&mut self.reply))
    }

    fn service_calls(&mut self) -> Result<Vec<OpenCall>, String> {
        Ok(self.calls.pop_front().unwrap())
    }
}

fn allocations(values: usize) -> usize {
    let call = |phase: &str| OpenCall {
        id: format!("svc#{phase}"),
        service: "svc".into(),
        method: "POST".into(),
        path: "/".into(),
        headers: [("x-tag".into(), HeaderValue::Many(vec!["a".into(); values]))].into(),
        body: to_raw_value(phase).unwrap(),
        started: true,
    };
    let calls = ["boot", "turn", "settle", "reply"].map(|phase| vec![call(phase)]);
    let mut host: LinkHost<OneStep> = LinkHost::new(OneStep {
        calls: calls.into(),
        reply: Vec::new(),
        seen: Vec::new(),
    });
    let before = ALLOCATIONS.get();
    let report = run_guided(&mut host, &GuidedConfig::new());
    let count = ALLOCATIONS.get() - before;
    assert!(report.failure.is_none());
    assert_eq!(report.total_steps, 1);
    assert_eq!(
        host.link().seen,
        [
            ("check", "boot"),
            ("choices", "boot"),
            ("reply", "settle"),
            ("check", "reply"),
            ("choices", "reply"),
        ]
        .map(|(op, phase)| (op, vec![call(phase)]))
    );
    count
}

#[test]
fn only_checks_need_a_second_copy_of_the_open_calls() {
    // Each check owns its input while the next choices still needs the same calls.
    // Allow two copies plus room for the wire buffers to grow, but not a third copy.
    const N: usize = 256;
    let small = allocations(2);
    let large = allocations(N);
    assert!(
        large < small + 2 * N + N / 2,
        "{small} vs {large} allocations"
    );
}
