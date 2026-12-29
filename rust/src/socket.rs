//! A tailnet TCP connection, shaped like the sockets of `cloudflare:sockets`.

use std::{cell::Cell, panic::AssertUnwindSafe, rc::Rc};

use js_sys::{Promise, PromiseWithResolvers, Uint8Array};
use tailscale::netstack::TcpStream;
use tokio::sync::{RwLock, watch};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::tokio::EventLoop;
use web_sys::{ReadableStream, ReadableStreamDefaultController, WritableStream};

use crate::{Result, error, promise, to_js};

struct Conn {
    rt: EventLoop,
    /// None once closed. Reads and writes hold the lock while they run.
    stream: RwLock<Option<TcpStream>>,
    /// Makes the reads and writes in progress let go of the lock.
    closing: watch::Sender<bool>,
    closed: PromiseWithResolvers,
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
    async fn close(&self) -> Result<()> {
        self.closing.send_replace(true);
        if let Some(stream) = self.stream.write().await.take() {
            let _ = stream.close().await;
        }
        let _ = self.closed.resolve().call0(&JsValue::NULL);
        Ok(())
    }

    /// Frees the stream when both directions are done, also if JS never closes it.
    async fn close_if_done(&self) -> Result<()> {
        if self.read_done.get() && self.write_done.get() {
            self.close().await?;
        }
        Ok(())
    }

    async fn read(&self, controller: &ReadableStreamDefaultController) -> Result<()> {
        match self.with(async |stream| stream.recv_bytes().await).await {
            Some(Ok(bytes)) if !bytes.is_empty() => {
                controller.enqueue_with_chunk(&Uint8Array::from(&bytes[..]))
            }
            Some(Err(e)) => {
                self.close().await?;
                Err(error(e))
            }
            Some(Ok(_)) | None => {
                self.read_done.set(true);
                self.close_if_done().await?;
                controller.close()
            }
        }
    }

    async fn write(&self, bytes: Vec<u8>) -> Result<()> {
        let sent = self.with(async |stream| {
            let mut rest = &bytes[..];
            while !rest.is_empty() {
                rest = &rest[stream.send(rest).await.map_err(error)?..];
            }
            Ok(())
        });
        let closed = || Err(error("the connection is closed"));
        sent.await.unwrap_or_else(closed)
    }

    async fn finish_writing(&self) -> Result<()> {
        let _ = self.with(async |stream| stream.shutdown().await).await;
        self.write_done.set(true);
        self.close_if_done().await
    }
}

type SharedConn = AssertUnwindSafe<Rc<Conn>>;

/// Runs `op` on the connection's event loop.
fn run(conn: &SharedConn, op: impl AsyncFnOnce(&Conn) -> Result<()> + 'static) -> Promise {
    let conn = Rc::clone(conn);
    let rt = conn.rt.clone();
    promise(&rt, async move {
        op(&conn).await?;
        Ok(JsValue::UNDEFINED)
    })
}

/// The underlying source of `Socket.readable`.
#[wasm_bindgen(private)]
pub struct Source(SharedConn);

#[wasm_bindgen]
impl Source {
    pub fn pull(&self, controller: ReadableStreamDefaultController) -> Promise {
        run(&self.0, async move |conn| conn.read(&controller).await)
    }

    pub fn cancel(&self) -> Promise {
        run(&self.0, async |conn| conn.close().await)
    }
}

/// The underlying sink of `Socket.writable`.
#[wasm_bindgen(private)]
pub struct Sink(SharedConn);

#[wasm_bindgen]
impl Sink {
    /// `chunk` is a `Uint8Array` or an `ArrayBuffer`.
    pub fn write(&self, chunk: &JsValue) -> Promise {
        let bytes = Uint8Array::new(chunk).to_vec();
        run(&self.0, async move |conn| conn.write(bytes).await)
    }

    pub fn close(&self) -> Promise {
        run(&self.0, async |conn| conn.finish_writing().await)
    }

    pub fn abort(&self) -> Promise {
        run(&self.0, async |conn| conn.close().await)
    }
}

#[wasm_bindgen]
pub struct Socket {
    conn: SharedConn,
    opened: Promise,
    readable: ReadableStream,
    writable: WritableStream,
}

#[wasm_bindgen]
impl Socket {
    pub(crate) fn new(rt: EventLoop, stream: TcpStream) -> Result<Self> {
        let opened = Promise::resolve(&to_js(serde_json::json!({
            "remoteAddress": stream.remote_addr(),
            "localAddress": stream.local_addr(),
        })));
        let conn = AssertUnwindSafe(Rc::new(Conn {
            rt,
            stream: RwLock::new(Some(stream)),
            closing: watch::Sender::new(false),
            closed: Promise::with_resolvers(),
            read_done: Cell::new(false),
            write_done: Cell::new(false),
        }));
        let source = JsValue::from(Source(AssertUnwindSafe(Rc::clone(&conn))));
        let sink = JsValue::from(Sink(AssertUnwindSafe(Rc::clone(&conn))));
        Ok(Self {
            conn,
            opened,
            readable: ReadableStream::new_with_underlying_source(source.unchecked_ref())?,
            writable: WritableStream::new_with_underlying_sink(sink.unchecked_ref())?,
        })
    }

    #[wasm_bindgen(getter)]
    pub fn readable(&self) -> ReadableStream {
        self.readable.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn writable(&self) -> WritableStream {
        self.writable.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn opened(&self) -> Promise {
        self.opened.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn closed(&self) -> Promise {
        self.conn.closed.promise()
    }

    pub fn close(&self) -> Promise {
        run(&self.conn, async |conn| conn.close().await)
    }
}
