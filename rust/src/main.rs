//! The engine behind the tailnet-do JS library: tailscale-rs, built for
//! `wasm32-unknown-emscripten`. `src/index.js` creates a [`Node`] for each
//! Durable Object.

mod http;
mod node;
mod sock;

use std::{cell::RefCell, fmt::Display, io, panic::AssertUnwindSafe, rc::Rc};

use js_sys::{Array, Function, Promise};
use node::{Handler, Inner, NodeConfig};
use tokio::task::spawn_local;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::tokio::EventLoop;
// Only for what it does as it loads. Nothing in an aborted wasm instance runs
// again, so it ends the isolate, and the next request or alarm starts a new one.
use worker as _;

fn main() {}

type Result<T = JsValue, E = JsValue> = std::result::Result<T, E>;

fn error(message: impl Display) -> JsValue {
    js_sys::Error::new(&message.to_string()).into()
}

fn to_js(value: serde_json::Value) -> JsValue {
    js_sys::JSON::parse(&value.to_string()).expect("serde_json writes valid JSON")
}

/// Runs `future` on `rt` and returns a promise for its result.
fn promise(rt: &EventLoop, future: impl Future<Output = Result> + 'static) -> Promise {
    let settle = Promise::with_resolvers();
    let promise = settle.promise();
    rt.schedule(future, move |result| {
        let _ = match result {
            Ok(Ok(value)) => settle.resolve().call1(&JsValue::NULL, &value),
            Ok(Err(e)) => settle.reject().call1(&JsValue::NULL, &e),
            Err(e) => settle.reject().call1(&JsValue::NULL, &error(e)),
        };
    });
    promise
}

/// A device on a tailnet.
///
/// Workers tie a socket to the Durable Object that opened it, so each node has
/// an event loop of its own. Dropping the node drops the loop and its tasks.
#[wasm_bindgen]
pub struct Node {
    rt: AssertUnwindSafe<EventLoop>,
    inner: AssertUnwindSafe<Rc<Inner>>,
}

#[wasm_bindgen]
impl Node {
    #[wasm_bindgen(constructor)]
    pub fn new(config: NodeConfig) -> Result<Node> {
        let node = Node {
            rt: AssertUnwindSafe(EventLoop::new()),
            inner: AssertUnwindSafe(Inner::new(config)?),
        };
        let inner = Rc::clone(&node.inner);
        node.start(async move { inner.run().await });
        Ok(node)
    }

    /// Runs `task` in the background for as long as the node lives.
    fn start(&self, task: impl Future<Output = ()> + 'static) {
        self.rt.schedule(async { drop(spawn_local(task)) }, |_| {});
    }

    /// Opens a TCP connection to a tailnet device, by IP or MagicDNS name.
    pub fn dial(&self, address: String) -> Promise {
        let inner = Rc::clone(&self.inner);
        promise(&self.rt, async move {
            let stream = inner.dial(&address).await.map_err(error)?;
            Ok(sock::Sock::new(EventLoop::current(), stream).into())
        })
    }

    /// Accepts tailnet TCP connections: `on_conn(sock, whois)`.
    pub fn listen(&self, port: u16, on_conn: Function) {
        self.accept(port, Handler::Tcp(on_conn));
    }

    /// Serves HTTP on a tailnet port. `handler` gets `({method, url, headers,
    /// body}, whois)` and returns a promise for `{status, headers, body}`.
    #[wasm_bindgen(js_name = serveHTTP)]
    pub fn serve_http(&self, port: u16, handler: Function) {
        self.accept(port, Handler::Http(handler));
    }

    fn accept(&self, port: u16, handler: Handler) {
        let released = self.inner.claim(port);
        self.start(Rc::clone(&self.inner).accept(port, released, handler));
    }

    pub fn unlisten(&self, port: u16) {
        self.inner.release(port);
    }

    /// Makes an HTTP request over the tailnet. Bodies are buffered.
    pub fn fetch(&self, request: http::Message) -> Promise {
        let inner = Rc::clone(&self.inner);
        promise(&self.rt, async move { http::fetch(&inner, request).await })
    }

    /// The identity of a tailnet device by `ip:port`, or null.
    pub fn whois(&self, address: String) -> Promise {
        let inner = Rc::clone(&self.inner);
        promise(&self.rt, async move {
            Ok(match address.parse() {
                Ok(address) => inner.whois(address).await,
                Err(_) => JsValue::NULL,
            })
        })
    }

    /// `{state, name, addrs}`, with the state names of the Go client.
    pub fn status(&self) -> JsValue {
        self.inner.status()
    }
}

thread_local! {
    static LOG: RefCell<Option<Function>> = const { RefCell::new(None) };
}

/// Sets the function that gets each line of the engine's log.
#[wasm_bindgen(js_name = setLog)]
pub fn set_log(log: Function) {
    LOG.set(Some(log));
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(|| LogWriter)
        .try_init();
}

struct LogWriter;

impl io::Write for LogWriter {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(line);
        LOG.with_borrow(|log| {
            if let Some(log) = log {
                let _ = log.call1(&JsValue::UNDEFINED, &text.trim_end().into());
            }
        });
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The `[name, value]` pairs of some HTTP headers.
fn header_pairs(headers: &hyper::HeaderMap) -> Array {
    headers
        .iter()
        .map(|(name, value)| {
            let value = String::from_utf8_lossy(value.as_bytes());
            Array::of2(&name.as_str().into(), &(&*value).into())
        })
        .collect()
}
