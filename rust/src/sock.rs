//! A tailnet TCP connection as the sock object that `src/index.js` expects.

use std::{cell::Cell, panic::AssertUnwindSafe, rc::Rc};

use js_sys::{Promise, Uint8Array};
use tailscale::netstack::TcpStream;
use tokio::sync::{RwLock, watch};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::tokio::EventLoop;

use crate::{Result, error, promise};

#[wasm_bindgen]
pub struct Sock {
    rt: AssertUnwindSafe<EventLoop>,
    conn: AssertUnwindSafe<Rc<Conn>>,
    local: String,
    remote: String,
}

struct Conn {
    /// None once closed. Reads and writes hold the lock while they run.
    stream: RwLock<Option<TcpStream>>,
    /// Makes the reads and writes in progress let go of the lock.
    closing: watch::Sender<bool>,
    read_done: Cell<bool>,
    write_done: Cell<bool>,
}

impl Conn {
    /// Runs `op` on the stream, or returns None if the connection is closed
    /// before it is done.
    async fn with<T>(&self, op: impl AsyncFnOnce(&TcpStream) -> T) -> Option<T> {
        let stream = self.stream.read().await;
        let mut closing = self.closing.subscribe();
        tokio::select! {
            biased;
            _ = closing.wait_for(|closing| *closing) => None,
            result = op(stream.as_ref()?) => Some(result),
        }
    }

    /// Closes the stream, but not under a read: the netstack panics if a command
    /// is waiting on a socket that is gone.
    async fn close(&self) {
        self.closing.send_replace(true);
        if let Some(stream) = self.stream.write().await.take() {
            let _ = stream.close().await;
        }
    }

    /// Frees the stream when both directions are done, also if JS never closes it.
    async fn close_if_done(&self) {
        if self.read_done.get() && self.write_done.get() {
            self.close().await;
        }
    }
}

#[wasm_bindgen]
impl Sock {
    pub(crate) fn new(rt: EventLoop, stream: TcpStream) -> Self {
        Self {
            rt: AssertUnwindSafe(rt),
            local: stream.local_addr().to_string(),
            remote: stream.remote_addr().to_string(),
            conn: AssertUnwindSafe(Rc::new(Conn {
                stream: RwLock::new(Some(stream)),
                closing: watch::Sender::new(false),
                read_done: Cell::new(false),
                write_done: Cell::new(false),
            })),
        }
    }

    #[wasm_bindgen(getter, js_name = localAddress)]
    pub fn local_address(&self) -> String {
        self.local.clone()
    }

    #[wasm_bindgen(getter, js_name = remoteAddress)]
    pub fn remote_address(&self) -> String {
        self.remote.clone()
    }

    /// Resolves to the next bytes, or null at the end.
    pub fn read(&self) -> Promise {
        let conn = Rc::clone(&self.conn);
        promise(&self.rt, async move {
            match conn.with(async |stream| stream.recv_bytes().await).await {
                Some(Ok(bytes)) if !bytes.is_empty() => Ok(Uint8Array::from(&bytes[..]).into()),
                Some(Err(e)) => Err(error(e)),
                Some(Ok(_)) | None => {
                    conn.read_done.set(true);
                    conn.close_if_done().await;
                    Ok(JsValue::NULL)
                }
            }
        })
    }

    pub fn write(&self, bytes: Vec<u8>) -> Promise {
        let conn = Rc::clone(&self.conn);
        promise(&self.rt, async move {
            let sent: Option<Result<()>> = conn
                .with(async |stream| {
                    let mut rest = &bytes[..];
                    while !rest.is_empty() {
                        rest = &rest[stream.send(rest).await.map_err(error)?..];
                    }
                    Ok(())
                })
                .await;
            sent.unwrap_or_else(|| Err(error("the connection is closed")))?;
            Ok(JsValue::UNDEFINED)
        })
    }

    #[wasm_bindgen(js_name = closeWrite)]
    pub fn close_write(&self) -> Promise {
        let conn = Rc::clone(&self.conn);
        promise(&self.rt, async move {
            let _ = conn.with(async |stream| stream.shutdown().await).await;
            conn.write_done.set(true);
            conn.close_if_done().await;
            Ok(JsValue::UNDEFINED)
        })
    }

    pub fn close(&self) {
        let conn = Rc::clone(&self.conn);
        self.rt.schedule(async move { conn.close().await }, |_| {});
    }
}
