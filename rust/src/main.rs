//! tailnet-do: put a Durable Object on a Tailscale tailnet.
//!
//! This is the library, tailscale-rs included, built for
//! `wasm32-unknown-emscripten`. JS sees [`tailnet::Tailnet`] and, through the few
//! lines in `src/index.js`, the methods in [`object`].

mod federation;
mod http;
mod node;
mod object;
mod options;
mod socket;
mod tailnet;

use std::{cell::RefCell, fmt::Display, io};

use js_sys::{Function, Promise};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, tokio::EventLoop};
use worker::console_log;

fn main() {}

type Result<T = JsValue, E = JsValue> = std::result::Result<T, E>;

// ---- JS plumbing ---------------------------------------------------------------

fn error(message: impl Display) -> JsValue {
    js_sys::Error::new(&message.to_string()).into()
}

/// The message of a JS exception.
fn describe(e: &JsValue) -> String {
    match e.dyn_ref::<js_sys::Error>() {
        Some(e) => e.message().into(),
        None => format!("{e:?}"),
    }
}

fn to_js(value: serde_json::Value) -> JsValue {
    js_sys::JSON::parse(&value.to_string()).expect("serde_json writes valid JSON")
}

/// Waits for a value that may be a promise, like `await`.
async fn resolve(value: JsValue) -> Result {
    JsFuture::from(Promise::resolve(&value)).await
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

// ---- logs ----------------------------------------------------------------------

thread_local! {
    /// The `onLog` functions. Without any, the log goes to the console.
    static LOG: RefCell<Vec<Function>> = const { RefCell::new(Vec::new()) };
}

/// Starts the log, and sends it to `on_log` too if there is one.
fn log_to(on_log: Option<Function>) {
    LOG.with_borrow_mut(|sinks| sinks.extend(on_log));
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
        let sinks = LOG.with_borrow(Vec::clone);
        if sinks.is_empty() {
            console_log!("{}", text.trim_end());
        }
        for sink in sinks {
            let _ = sink.call1(&JsValue::NULL, &text.trim_end().into());
        }
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
