//! The API for JS. README.md describes it.

use std::{panic::AssertUnwindSafe, rc::Rc, time::Duration};

use js_sys::{Date, Function, Object, Promise, Reflect, WeakMap};
use tokio::{task::spawn_local, time::timeout};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, tokio::EventLoop};
use web_sys::RequestInit;

use crate::{
    Result, error, http,
    node::{Handler, Node},
    options::{JsOptions, Options, State},
    promise,
    socket::Socket,
    to_js,
};

/// How often the alarm goes off that keeps an object in memory.
const KEEP_ALIVE_MS: f64 = 20_000.0;

const READY_TIMEOUT_MS: f64 = 30_000.0;

thread_local! {
    /// The promise for the [`Tailnet`] of each `ctx`.
    static STARTED: WeakMap = WeakMap::new();
}

/// A device on a tailnet.
///
/// Workers tie a socket to the Durable Object that opened it, so each node has
/// an event loop of its own. Dropping the node drops the loop and its tasks.
#[wasm_bindgen]
pub struct Tailnet {
    rt: AssertUnwindSafe<EventLoop>,
    node: AssertUnwindSafe<Rc<Node>>,
}

#[wasm_bindgen]
impl Tailnet {
    /// Joins the tailnet from a Durable Object. Repeated calls with the same `ctx`
    /// return the same node.
    pub fn start(ctx: State, options: Option<JsOptions>) -> Promise {
        if let Ok(started) = STARTED.with(|s| s.get(ctx.unchecked_ref())).dyn_into() {
            return started;
        }
        let started = match Self::create(&ctx, options) {
            Ok(started) => started,
            Err(e) => return Promise::reject(&e),
        };
        STARTED.with(|s| s.set(ctx.unchecked_ref(), &started));
        started
    }

    fn create(ctx: &State, options: Option<JsOptions>) -> Result<Promise> {
        let options = options.unwrap_or_else(|| Object::new().unchecked_into());
        let node = Rc::new(Node::new(ctx.clone(), Options::new(&options)?));
        let rt = EventLoop::new();
        let tailnet = Self {
            rt: AssertUnwindSafe(rt.clone()),
            node: AssertUnwindSafe(node.clone()),
        };
        let alarm = tailnet.set_alarm()?;
        tailnet.spawn(async move { node.run().await });
        let ctx = ctx.clone();
        Ok(promise(&rt, async move {
            if let Err(e) = JsFuture::from(alarm).await {
                STARTED.with(|s| s.delete(ctx.unchecked_ref()));
                return Err(e);
            }
            Ok(tailnet.into())
        }))
    }

    /// Runs `task` in the background for as long as the node lives.
    fn spawn(&self, task: impl Future<Output = ()> + 'static) {
        self.rt.schedule(async { drop(spawn_local(task)) }, |_| {});
    }

    fn set_alarm(&self) -> Result<Promise> {
        if !self.node.options.keep_alive {
            return Ok(Promise::resolve(&JsValue::UNDEFINED));
        }
        let storage = self.node.ctx.storage();
        storage.set_alarm(Date::now() + KEEP_ALIVE_MS)
    }

    /// Call it from the `alarm()` of a Durable Object that has one.
    pub fn alarm(&self) -> Promise {
        self.set_alarm().unwrap_or_else(|e| Promise::reject(&e))
    }

    /// The current state: `{ state, name?, addrs?, loginURL?, error? }`.
    pub fn status(&self) -> JsValue {
        to_js(self.node.status())
    }

    /// Resolves to the status once the node is on the tailnet.
    pub fn ready(&self, timeout_ms: Option<f64>) -> Promise {
        let limit = Duration::from_millis(timeout_ms.unwrap_or(READY_TIMEOUT_MS) as u64);
        let node = Rc::clone(&self.node);
        promise(&self.rt, async move {
            match timeout(limit, node.running()).await {
                Ok(()) => Ok(to_js(node.status())),
                Err(_) => Err(error(format!("tailnet not running: {}", node.status()))),
            }
        })
    }

    /// Opens a TCP connection to a tailnet device: `"host:port"` or
    /// `{ hostname, port }`, where MagicDNS names work.
    pub fn connect(&self, address: JsValue) -> Promise {
        let address = address.as_string().unwrap_or_else(|| {
            let field = |name: &str| Reflect::get(&address, &name.into()).unwrap_or_default();
            let port = field("port").as_f64().unwrap_or_default();
            format!(
                "{}:{port}",
                field("hostname").as_string().unwrap_or_default()
            )
        });
        let node = Rc::clone(&self.node);
        promise(&self.rt, async move {
            let stream = node.dial(&address).await.map_err(error)?;
            Ok(Socket::new(EventLoop::current(), stream)?.into())
        })
    }

    /// `fetch()` over the tailnet, for http:// URLs. Bodies are buffered.
    pub fn fetch(&self, input: JsValue, init: Option<RequestInit>) -> Promise {
        let node = Rc::clone(&self.node);
        promise(&self.rt, async move {
            http::fetch(&node, &input, &init.unwrap_or_default()).await
        })
    }

    /// Accepts TCP connections on a tailnet port: `onSocket(socket, whois)`.
    pub fn listen(&self, port: u16, on_socket: Function) -> Listener {
        self.accept(port, Handler::Tcp(on_socket))
    }

    /// Serves HTTP on a tailnet port. `handler(request, whois)` returns a
    /// `Response`, or a promise for one.
    pub fn serve(&self, port: u16, handler: Function) -> Listener {
        self.accept(port, Handler::Http(handler))
    }

    fn accept(&self, port: u16, handler: Handler) -> Listener {
        let released = self.node.claim(port);
        self.spawn(Rc::clone(&self.node).accept(port, released, handler));
        Listener {
            node: AssertUnwindSafe(Rc::clone(&self.node)),
            port,
        }
    }

    /// The identity of a tailnet device by `"ip:port"`, `{ nodeName, tags, addr }`,
    /// or null.
    pub fn whois(&self, address: String) -> Promise {
        let node = Rc::clone(&self.node);
        promise(&self.rt, async move {
            Ok(match address.parse() {
                Ok(address) => node.whois(address).await,
                Err(_) => JsValue::NULL,
            })
        })
    }
}

/// A port that the node listens on.
#[wasm_bindgen]
pub struct Listener {
    node: AssertUnwindSafe<Rc<Node>>,
    port: u16,
}

#[wasm_bindgen]
impl Listener {
    pub fn close(&self) {
        self.node.release(self.port);
    }
}
