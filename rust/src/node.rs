//! Gets a device on the tailnet and keeps it there.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    fmt::Display,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    rc::Rc,
    time::Duration,
};

use js_sys::{Function, Promise};
use serde_json::json;
use tailscale::{
    Config, Device, Error, InternalErrorKind, NodeInfo,
    keys::{NodeState, PersistState},
    netstack::TcpStream,
};
use tokio::{
    sync::{Notify, oneshot, watch},
    task::spawn_local,
    time::{sleep, timeout},
};
use ts_control::RegistrationError;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, tokio::EventLoop};

use crate::{Result, error, http, sock::Sock, to_js};

/// The storage key of the device's private keys. Not one that the Go engine used
/// before: an object from that time becomes a new device.
const KEYS: &str = "rust-keys";

/// How long control may take to answer.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long to wait for someone to open a login URL before getting a new one.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// How often to check that the connection to control is still there, and how long
/// it may take to come back by itself.
const CHECK_INTERVAL: Duration = Duration::from_secs(10);

const MIN_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(5 * 60);

#[wasm_bindgen]
extern "C" {
    /// What `src/index.js` passes to the constructor of `Node`.
    pub type NodeConfig;

    #[wasm_bindgen(method, getter, js_name = authKey)]
    fn auth_key(this: &NodeConfig) -> String;
    #[wasm_bindgen(method, getter, js_name = getAuthKey)]
    fn auth_key_minter(this: &NodeConfig) -> Option<Function>;
    #[wasm_bindgen(method, getter)]
    fn hostname(this: &NodeConfig) -> String;
    #[wasm_bindgen(method, getter, js_name = controlURL)]
    fn control_url(this: &NodeConfig) -> String;
    #[wasm_bindgen(method, getter)]
    fn ephemeral(this: &NodeConfig) -> bool;
    #[wasm_bindgen(method, getter)]
    fn tags(this: &NodeConfig) -> Vec<String>;
    #[wasm_bindgen(method, catch, js_name = getState)]
    fn get_state(this: &NodeConfig, key: &str) -> Result<Option<String>>;
    #[wasm_bindgen(method, catch, js_name = setState)]
    fn set_state(this: &NodeConfig, key: &str, value: &str) -> Result<()>;
    #[wasm_bindgen(method, catch, js_name = onStatus)]
    fn on_status(this: &NodeConfig, status: &JsValue) -> Result<()>;
}

/// What to do with the connections to a port.
pub enum Handler {
    Tcp(Function),
    Http(Function),
}

/// A device that control has let onto the tailnet.
#[derive(Clone)]
struct Online {
    device: Device,
    name: String,
    v4: Ipv4Addr,
    v6: Ipv6Addr,
}

impl Online {
    fn new(device: Device, node: &NodeInfo) -> Self {
        Self {
            device,
            name: node.fqdn(false),
            v4: node.tailnet_address.ipv4.addr(),
            v6: node.tailnet_address.ipv6.addr(),
        }
    }
}

pub struct Inner {
    js: NodeConfig,
    control_url: Option<url::Url>,
    state: Cell<&'static str>,
    online: watch::Sender<Option<Online>>,
    /// Tells `run` that the device's netstack is gone.
    broken: Notify,
    /// The ports in use. Dropping a sender stops the port's accept loop.
    ports: RefCell<HashMap<u16, oneshot::Sender<()>>>,
}

impl Inner {
    pub fn new(js: NodeConfig) -> Result<Rc<Self>> {
        let control_url = match js.control_url() {
            url if url.is_empty() => None,
            url => Some(url.parse().map_err(|e| error(format!("controlURL: {e}")))?),
        };
        Ok(Rc::new(Self {
            js,
            control_url,
            state: Cell::new("NoState"),
            online: watch::Sender::new(None),
            broken: Notify::new(),
            ports: Default::default(),
        }))
    }

    pub fn status(&self) -> JsValue {
        let mut status = json!({ "state": self.state.get() });
        if let Some(online) = &*self.online.borrow() {
            status["name"] = json!(online.name);
            status["addrs"] = json!([online.v4, online.v6]);
        }
        to_js(status)
    }

    fn report(&self, status: serde_json::Value) {
        if let Err(e) = self.js.on_status(&to_js(status)) {
            tracing::error!(error = ?e, "onStatus failed");
        }
    }

    fn set_state(&self, state: &'static str) {
        self.state.set(state);
        self.report(json!({ "state": state }));
    }

    // ---- staying online ----------------------------------------------------

    /// Connects, and connects again whenever control is lost.
    pub async fn run(&self) {
        let mut wait = MIN_RETRY;
        loop {
            match self.connect().await {
                Ok((device, node)) => {
                    wait = MIN_RETRY;
                    // The old device kept its connections until now, in case only
                    // control was down.
                    self.replace(Some(Online::new(device.clone(), &node)));
                    self.set_state("Running");
                    self.report(json!({ "error": null, "loginURL": null }));
                    self.watch(device, node).await;
                    tracing::warn!("lost the connection to control, connecting again");
                }
                Err(e) => {
                    tracing::error!("{e}; trying again in {wait:?}");
                    self.report(json!({ "error": e }));
                    sleep(wait).await;
                    wait = (2 * wait).min(MAX_RETRY);
                }
            }
        }
    }

    fn replace(&self, online: Option<Online>) {
        if let Some(old) = self.online.send_replace(online) {
            spawn_local(async move { old.device.force_shutdown(Some(CONTROL_TIMEOUT)).await });
        }
    }

    /// Returns once the device has lost control, which tailscale-rs gives up on
    /// after a few quick failures.
    async fn watch(&self, device: Device, mut node: NodeInfo) {
        loop {
            tokio::select! {
                _ = sleep(CHECK_INTERVAL) => {}
                _ = self.broken.notified() => return,
            }
            let Ok(Ok(now)) = timeout(CHECK_INTERVAL, device.self_node()).await else {
                return;
            };
            if now.tailnet_address != node.tailnet_address || now.fqdn(false) != node.fqdn(false) {
                self.online
                    .send_replace(Some(Online::new(device.clone(), &now)));
                node = now;
            }
        }
    }

    /// Logs in and waits to be let onto the tailnet.
    async fn connect(&self) -> Result<(Device, NodeInfo), String> {
        let (key_state, new) = self.keys()?;
        let mut config = Config {
            key_state,
            client_name: Some("tailnet-do".into()),
            requested_hostname: Some(match self.js.hostname() {
                name if name.is_empty() => "tailnet-do".into(),
                name => name,
            }),
            requested_tags: self.js.tags(),
            ephemeral: self.js.ephemeral(),
            ..Default::default()
        };
        if let Some(url) = &self.control_url {
            config.control_server_url = url.clone();
        }

        self.log_in(&config, new).await?;
        // The device registers too, but without a key: a key may work only once,
        // and now control knows the device.
        let device = in_time(Device::new(&config, None)).await?;
        let node = in_time(device.self_node()).await?;
        Ok((device, node))
    }

    /// Registers the device's keys with control, with an auth key or a login URL
    /// if control doesn't know them.
    async fn log_in(&self, config: &Config, new: bool) -> Result<(), String> {
        let url = &config.control_server_url;
        let keys = NodeState::from(&config.key_state);
        let config = config.into();
        let conn = in_time(ts_control::connect(url, &keys.machine_keys)).await?;

        let mut auth_key = if new { self.auth_key().await? } else { None };
        let mut login_url = None;
        loop {
            // With a login URL, control answers once someone has opened it.
            let limit = match &login_url {
                None => CONTROL_TIMEOUT,
                Some(_) => LOGIN_TIMEOUT,
            };
            let key = auth_key.as_deref();
            let registered = ts_control::register(&config, url, key, login_url, &keys, &conn);
            let refusal = match timeout(limit, registered).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(refusal)) => refusal,
                Err(_) => return Err("control did not answer the login in time".into()),
            };
            if !matches!(
                refusal,
                RegistrationError::NetworkError | RegistrationError::Internal(_)
            ) {
                // Control has let go of the device, so this is not an outage.
                self.replace(None);
            }
            match refusal {
                RegistrationError::MachineNotAuthorized(Some(url)) => {
                    self.set_state("NeedsLogin");
                    if auth_key.is_none() {
                        auth_key = self.auth_key().await?;
                        if auth_key.is_some() {
                            login_url = None;
                            continue;
                        }
                    }
                    self.report(json!({ "loginURL": url.as_str() }));
                    login_url = Some(url);
                }
                RegistrationError::MachineNotAuthorized(None) => {
                    self.set_state("NeedsMachineAuth");
                    return Err(
                        "an admin has to approve the device in the Tailscale admin console".into(),
                    );
                }
                RegistrationError::NodeKeyExpired => {
                    self.set_state("NeedsLogin");
                    return Err("the device's key has expired: turn off key expiry for it in the Tailscale admin console".into());
                }
                e => return Err(e.to_string()),
            }
        }
    }

    /// The device's keys, and whether they are new.
    fn keys(&self) -> Result<(PersistState, bool), String> {
        let stored = self.js.get_state(KEYS).map_err(|e| describe(&e))?;
        if let Some(stored) = stored {
            let keys = serde_json::from_str(&stored).map_err(|e| format!("stored keys: {e}"))?;
            return Ok((keys, false));
        }
        let keys = PersistState::default();
        let json = serde_json::to_string(&keys).expect("keys are plain data");
        self.js.set_state(KEYS, &json).map_err(|e| describe(&e))?;
        Ok((keys, true))
    }

    /// The auth key from the options, or a new one if they say how to get it.
    async fn auth_key(&self) -> Result<Option<String>, String> {
        let key = self.js.auth_key();
        if !key.is_empty() {
            return Ok(Some(key));
        }
        let Some(mint) = self.js.auth_key_minter() else {
            return Ok(None);
        };
        let key = async { JsFuture::from(Promise::resolve(&mint.call0(&JsValue::NULL)?)).await };
        let key = key.await.map_err(|e| describe(&e))?;
        Ok(key.as_string())
    }

    // ---- connections -------------------------------------------------------

    fn online(&self) -> Result<Online, String> {
        let online = self.online.borrow().clone();
        online.ok_or_else(|| "the node is not on the tailnet yet".into())
    }

    /// Starts over if `e` means that the device's netstack is gone. Its other
    /// actors come back by themselves, but the device can't reach a new netstack.
    fn check(&self, e: Error) -> String {
        if let Error::Internal(InternalErrorKind::InternalChannelClosed) = e {
            self.broken.notify_one();
        }
        e.to_string()
    }

    pub async fn dial(&self, address: &str) -> Result<TcpStream, String> {
        let (host, port) = address
            .rsplit_once(':')
            .and_then(|(host, port)| Some((host, port.parse().ok()?)))
            .ok_or_else(|| format!("{address:?} is not host:port"))?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let Online { device, .. } = self.online()?;

        // Only devices. tailscale-rs would also use the routes that peers
        // advertise, all of the internet included if there is an exit node.
        let ip = match host.parse::<IpAddr>() {
            Ok(ip) => device
                .peer_by_tailnet_ip(ip)
                .await
                .map(|peer| peer.map(|_| ip)),
            Err(_) => device
                .peer_by_name(&host.to_ascii_lowercase())
                .await
                .map(|peer| peer.map(|peer| peer.tailnet_address.ipv4.addr().into())),
        };
        let ip = ip
            .map_err(|e| self.check(e))?
            .ok_or_else(|| format!("no device on the tailnet is called {host}"))?;
        device
            .tcp_connect((ip, port).into())
            .await
            .map_err(|e| format!("dial {address}: {}", self.check(e)))
    }

    pub async fn whois(&self, address: SocketAddr) -> JsValue {
        let Ok(Online { device, .. }) = self.online() else {
            return JsValue::NULL;
        };
        match device.peer_by_tailnet_ip(address.ip()).await {
            Ok(Some(peer)) => to_js(json!({
                "addr": address,
                "nodeName": peer.fqdn(false),
                "tags": peer.tags,
            })),
            _ => JsValue::NULL,
        }
    }

    // ---- ports -------------------------------------------------------------

    /// Takes a port, from an earlier listener if there is one. The result
    /// resolves when the port is taken away again.
    pub fn claim(&self, port: u16) -> oneshot::Receiver<()> {
        let (release, released) = oneshot::channel();
        self.ports.borrow_mut().insert(port, release);
        released
    }

    pub fn release(&self, port: u16) {
        self.ports.borrow_mut().remove(&port);
    }

    /// Accepts connections on a port, now or once the node is online, until the
    /// port is released.
    pub async fn accept(
        self: Rc<Self>,
        port: u16,
        released: oneshot::Receiver<()>,
        handler: Handler,
    ) {
        let handler = Rc::new(handler);
        let accept = async {
            let mut online = self.online.subscribe();
            loop {
                let Some(Online { device, v4, v6, .. }) = online.borrow_and_update().clone() else {
                    let _ = online.changed().await;
                    continue;
                };
                let e = tokio::select! {
                    _ = online.changed() => continue,
                    e = self.accept_on(&device, (v4, port).into(), &handler) => e,
                    e = self.accept_on(&device, (v6, port).into(), &handler) => e,
                };
                tracing::error!("port {port}: {}", self.check(e));
                sleep(MIN_RETRY).await;
            }
        };
        tokio::select! {
            _ = released => {}
            _ = accept => {}
        }
    }

    async fn accept_on(
        self: &Rc<Self>,
        device: &Device,
        address: SocketAddr,
        handler: &Rc<Handler>,
    ) -> Error {
        let listener = match device.tcp_listen(address).await {
            Ok(listener) => listener,
            Err(e) => return e,
        };
        loop {
            match listener.accept().await {
                Ok(stream) => {
                    let (inner, handler) = (self.clone(), handler.clone());
                    spawn_local(async move { inner.handle(stream, &handler).await });
                }
                Err(e) => return e.into(),
            }
        }
    }

    async fn handle(&self, stream: TcpStream, handler: &Handler) {
        let who = self.whois(stream.remote_addr()).await;
        match handler {
            Handler::Tcp(on_conn) => {
                let sock = Sock::new(EventLoop::current(), stream);
                if let Err(e) = on_conn.call2(&JsValue::NULL, &sock.into(), &who) {
                    tracing::error!("listen handler: {}", describe(&e));
                }
            }
            Handler::Http(handler) => http::serve(stream, who, handler).await,
        }
    }
}

/// Waits for control, but not forever.
async fn in_time<T, E: Display>(call: impl Future<Output = Result<T, E>>) -> Result<T, String> {
    match timeout(CONTROL_TIMEOUT, call).await {
        Ok(result) => result.map_err(|e| format!("control: {e}")),
        Err(_) => Err("control did not answer in time".into()),
    }
}

/// The message of a JS exception.
pub fn describe(e: &JsValue) -> String {
    match e.dyn_ref::<js_sys::Error>() {
        Some(e) => e.message().into(),
        None => format!("{e:?}"),
    }
}
