//! What JS passes to `Tailnet.start()`. README.md describes the options.

use js_sys::{Array, Function, Promise};
use wasm_bindgen::prelude::*;

use crate::{Result, error, federation::Federation, log_to};

#[wasm_bindgen]
extern "C" {
    /// The `ctx` of a Durable Object.
    #[derive(Clone)]
    pub type State;
    #[wasm_bindgen(method, getter)]
    pub fn storage(this: &State) -> Storage;

    pub type Storage;
    #[wasm_bindgen(method, getter)]
    pub fn kv(this: &Storage) -> Kv;
    #[wasm_bindgen(method, catch, js_name = setAlarm)]
    pub fn set_alarm(this: &Storage, at: f64) -> Result<Promise>;

    pub type Kv;
    #[wasm_bindgen(method, catch)]
    pub fn get(this: &Kv, key: &str) -> Result<Option<String>>;
    #[wasm_bindgen(method, catch)]
    pub fn put(this: &Kv, key: &str, value: &str) -> Result<()>;

    /// Something that signs OIDC tokens, such as an `oidc_tokens` binding.
    pub type IdToken;
    #[wasm_bindgen(method, catch, js_name = getToken)]
    pub fn get_token(this: &IdToken) -> Result<JsValue>;

    pub type JsOptions;
    #[wasm_bindgen(method, getter, js_name = authKey)]
    fn auth_key(this: &JsOptions) -> Option<String>;
    #[wasm_bindgen(method, getter, js_name = clientID)]
    fn client_id(this: &JsOptions) -> Option<String>;
    #[wasm_bindgen(method, getter, js_name = idToken)]
    fn id_token(this: &JsOptions) -> Option<IdToken>;
    #[wasm_bindgen(method, getter)]
    fn preauthorized(this: &JsOptions) -> JsValue;
    #[wasm_bindgen(method, getter)]
    fn hostname(this: &JsOptions) -> Option<String>;
    #[wasm_bindgen(method, getter, js_name = controlURL)]
    fn control_url(this: &JsOptions) -> Option<String>;
    #[wasm_bindgen(method, getter)]
    fn ephemeral(this: &JsOptions) -> JsValue;
    #[wasm_bindgen(method, getter)]
    fn tags(this: &JsOptions) -> Option<Vec<String>>;
    #[wasm_bindgen(method, getter, js_name = keepAlive)]
    fn keep_alive(this: &JsOptions) -> Option<bool>;
    #[wasm_bindgen(method, getter, js_name = statePrefix)]
    fn state_prefix(this: &JsOptions) -> Option<String>;
    #[wasm_bindgen(method, getter, js_name = onLog)]
    fn on_log(this: &JsOptions) -> Option<Function>;
    #[wasm_bindgen(method, getter, js_name = exitNode)]
    fn exit_node(this: &JsOptions) -> JsValue;
    #[wasm_bindgen(method, getter, js_name = advertiseRoutes)]
    fn advertise_routes(this: &JsOptions) -> Option<Array>;
}

/// How to log in.
pub enum Login {
    AuthKey(String),
    Federation(Federation),
    /// With a URL that someone has to open.
    Interactive,
}

pub struct Options {
    pub login: Login,
    pub hostname: String,
    pub control_url: Option<url::Url>,
    pub ephemeral: bool,
    pub tags: Vec<String>,
    pub keep_alive: bool,
    pub state_prefix: String,
}

impl Options {
    pub fn new(js: &JsOptions) -> Result<Self> {
        let not_empty = |s: Option<String>| s.filter(|s| !s.is_empty());
        if js.exit_node().is_truthy() || js.advertise_routes().is_some_and(|r| r.length() > 0) {
            // It was possible once. Don't come up as a node that forwards nothing.
            return Err(error(
                "tailnet: exitNode and advertiseRoutes are not supported anymore",
            ));
        }
        let control_url = match not_empty(js.control_url()) {
            Some(url) => Some(
                url.parse()
                    .map_err(|e| error(format!("tailnet: controlURL: {e}")))?,
            ),
            None => None,
        };
        let tags = js.tags().unwrap_or_default();
        let ephemeral = js.ephemeral().is_truthy();
        let login = match (
            not_empty(js.auth_key()),
            not_empty(js.client_id()),
            js.id_token(),
        ) {
            (Some(key), _, _) => Login::AuthKey(key),
            (None, None, None) => Login::Interactive,
            (None, None, Some(_)) => {
                return Err(error(
                    "tailnet: idToken needs clientID, the Tailscale federated identity's client ID",
                ));
            }
            (None, Some(_), None) => {
                return Err(error(
                    "tailnet: clientID needs idToken, an oidc_tokens binding (or authKey instead)",
                ));
            }
            (None, Some(_), Some(_)) if tags.is_empty() => {
                return Err(error(
                    "tailnet: logging in with clientID needs at least one tag in tags",
                ));
            }
            (None, Some(client_id), Some(id_token)) => Login::Federation(Federation {
                client_id,
                id_token,
                api: control_url.clone(),
                tags: tags.clone(),
                ephemeral,
                preauthorized: js.preauthorized().is_truthy(),
            }),
        };
        log_to(js.on_log());
        Ok(Self {
            login,
            hostname: not_empty(js.hostname()).unwrap_or_else(|| "tailnet-do".into()),
            control_url,
            ephemeral,
            tags,
            keep_alive: js.keep_alive().unwrap_or(true),
            state_prefix: js.state_prefix().unwrap_or_else(|| "tailnet:".into()),
        })
    }
}
