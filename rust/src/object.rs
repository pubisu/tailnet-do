//! The methods of `TailnetObject`, a Durable Object that is on the tailnet.
//!
//! `src/index.js` puts them on the class, since one from Rust can't extend
//! `DurableObject`. They get at what a subclass overrides through `this`.

use std::panic::AssertUnwindSafe;

use js_sys::{Object, Promise, Reflect, WeakMap};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, future_to_promise};
use web_sys::RequestInit;

use crate::{
    Result,
    options::{JsOptions, State},
    resolve,
    tailnet::Tailnet,
};

#[wasm_bindgen]
extern "C" {
    #[derive(Clone)]
    type TailnetObject;
    #[wasm_bindgen(method, getter)]
    fn ctx(this: &TailnetObject) -> State;
    #[wasm_bindgen(method, getter)]
    fn env(this: &TailnetObject) -> JsValue;
    #[wasm_bindgen(method, catch, js_name = tailnetOptions)]
    fn options(this: &TailnetObject) -> Result<Option<JsOptions>>;
    #[wasm_bindgen(method, catch, js_name = onTailnet)]
    fn on_tailnet(this: &TailnetObject, tailnet: &JsValue) -> Result<JsValue>;
    #[wasm_bindgen(method, catch)]
    fn tailnet(this: &TailnetObject) -> Result<Promise>;

    /// A [`Tailnet`] that JS holds.
    #[wasm_bindgen(js_name = Tailnet)]
    type JsTailnet;
    #[wasm_bindgen(method)]
    fn status(this: &JsTailnet) -> JsValue;
    #[wasm_bindgen(method)]
    fn alarm(this: &JsTailnet) -> Promise;
    #[wasm_bindgen(method)]
    fn ready(this: &JsTailnet) -> Promise;
    #[wasm_bindgen(method)]
    fn connect(this: &JsTailnet, address: &JsValue) -> Promise;
    #[wasm_bindgen(method)]
    fn fetch(this: &JsTailnet, input: &JsValue, init: Option<RequestInit>) -> Promise;
}

thread_local! {
    /// The promise of [`tailnet`] for each object.
    static TAILNETS: WeakMap = WeakMap::new();
}

/// Runs `op` with the object's node.
fn with_tailnet(this: &JsValue, op: impl AsyncFnOnce(JsTailnet) -> Result + 'static) -> Promise {
    let this: TailnetObject = this.clone().unchecked_into();
    future_to_promise(AssertUnwindSafe(async move {
        let tailnet = JsFuture::from(this.tailnet()?).await?;
        op(tailnet.unchecked_into()).await
    }))
}

/// The options for `Tailnet.start()`, from the `TS_*` variables. To override.
#[wasm_bindgen(this, js_name = tailnetOptions)]
pub fn tailnet_options(this: &JsValue) -> Result {
    let env = this.unchecked_ref::<TailnetObject>().env();
    let options = Object::new();
    let set = |name: &str, value: &JsValue| Reflect::set(&options, &name.into(), value);
    for (name, variable) in [
        ("authKey", "TS_AUTHKEY"),
        ("clientID", "TS_CLIENT_ID"),
        ("controlURL", "TS_CONTROL_URL"),
        ("hostname", "TS_HOSTNAME"),
        ("idToken", "TS_OIDC"),
    ] {
        set(name, &Reflect::get(&env, &variable.into())?)?;
    }
    if let Some(tags) = Reflect::get(&env, &"TS_TAGS".into())?.as_string() {
        let tags = tags.split(|c: char| c.is_whitespace() || c == ',');
        let tags: Vec<String> = tags.filter(|t| !t.is_empty()).map(Into::into).collect();
        set("tags", &tags.into())?;
    }
    Ok(options.into())
}

/// Called once after the node is created, to set up `serve()` and `listen()`. To
/// override.
#[wasm_bindgen(this, js_name = onTailnet)]
pub fn on_tailnet(_this: &JsValue, _tailnet: &JsValue) {}

/// The object's [`Tailnet`], which joins the tailnet on the first call.
#[wasm_bindgen(this)]
pub fn tailnet(this: &JsValue) -> Promise {
    let key: &Object = this.unchecked_ref();
    if let Ok(tailnet) = TAILNETS.with(|t| t.get(key)).dyn_into() {
        return tailnet;
    }
    let object: TailnetObject = this.clone().unchecked_into();
    let tailnet = future_to_promise(async move {
        let start = async {
            let started = Tailnet::start(object.ctx(), object.options()?);
            let tailnet = JsFuture::from(started).await?;
            resolve(object.on_tailnet(&tailnet)?).await?;
            Ok(tailnet)
        };
        start.await.inspect_err(|_| {
            TAILNETS.with(|t| t.delete(object.unchecked_ref()));
        })
    });
    TAILNETS.with(|t| t.set(key, &tailnet));
    tailnet
}

/// Keeps the object in memory, and brings it back if it is not.
#[wasm_bindgen(this)]
pub fn alarm(this: &JsValue) -> Promise {
    with_tailnet(this, async |tailnet| JsFuture::from(tailnet.alarm()).await)
}

/// RPC: the node's status.
#[wasm_bindgen(this, js_name = tailnetStatus)]
pub fn tailnet_status(this: &JsValue) -> Promise {
    with_tailnet(this, async |tailnet| Ok(tailnet.status()))
}

/// RPC: opens a TCP connection into the tailnet, `{ readable, writable }`.
#[wasm_bindgen(this, js_name = tailnetConnect)]
pub fn tailnet_connect(this: &JsValue, address: JsValue) -> Promise {
    with_tailnet(this, async move |tailnet| {
        JsFuture::from(tailnet.ready()).await?;
        let socket = JsFuture::from(tailnet.connect(&address)).await?;
        let streams = Object::new();
        for name in ["readable", "writable"].map(JsValue::from) {
            Reflect::set(&streams, &name, &Reflect::get(&socket, &name)?)?;
        }
        Ok(streams.into())
    })
}

/// RPC: `fetch()` over the tailnet.
#[wasm_bindgen(this, js_name = tailnetFetch)]
pub fn tailnet_fetch(this: &JsValue, input: JsValue, init: Option<RequestInit>) -> Promise {
    with_tailnet(this, async move |tailnet| {
        JsFuture::from(tailnet.ready()).await?;
        JsFuture::from(tailnet.fetch(&input, init)).await
    })
}
