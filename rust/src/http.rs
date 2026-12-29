//! HTTP over tailnet connections, with buffered bodies.

use std::{convert::Infallible, time::Duration};

use http_body_util::{BodyExt, Full};
use hyper::{
    HeaderMap, Request, Response, StatusCode, Uri,
    body::{Bytes, Incoming},
    header::{self, HOST, HeaderName, HeaderValue},
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use js_sys::{Array, Function, Object, Promise, Reflect, Uint8Array};
use tailscale::netstack::TcpStream;
use tokio::{task::spawn_local, time::timeout};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use crate::{
    Result, error, header_pairs,
    node::{Inner, describe},
};

const FETCH_TIMEOUT: Duration = Duration::from_secs(60);

#[wasm_bindgen]
extern "C" {
    /// A request, `{method, url, headers, body}`, or a response, `{status,
    /// headers, body}`. `headers` has `[name, value]` pairs.
    pub type Message;

    #[wasm_bindgen(method, getter)]
    fn method(this: &Message) -> String;
    #[wasm_bindgen(method, getter)]
    fn url(this: &Message) -> String;
    #[wasm_bindgen(method, getter)]
    fn status(this: &Message) -> u16;
    #[wasm_bindgen(method, getter)]
    fn headers(this: &Message) -> Option<Array>;
    #[wasm_bindgen(method, getter)]
    fn body(this: &Message) -> Option<Uint8Array>;
}

/// The headers and body to send. Headers that are about the connection, which
/// is not the one the message came from, are left out.
fn parts_to_send(message: &Message) -> Result<(HeaderMap, Full<Bytes>)> {
    let mut headers = HeaderMap::new();
    for pair in message.headers().iter().flat_map(|headers| headers.iter()) {
        let pair: Array = pair.unchecked_into();
        let (name, value) = (pair.get(0).as_string(), pair.get(1).as_string());
        let name: HeaderName = name.unwrap_or_default().parse().map_err(error)?;
        if !matches!(
            name,
            header::CONNECTION
                | header::CONTENT_LENGTH
                | header::EXPECT
                | header::HOST
                | header::TRANSFER_ENCODING
                | header::UPGRADE
        ) {
            let value = HeaderValue::from_str(&value.unwrap_or_default()).map_err(error)?;
            headers.append(name, value);
        }
    }
    let body = message.body().map(|body| body.to_vec()).unwrap_or_default();
    Ok((headers, Full::new(body.into())))
}

fn object(fields: &[(&str, JsValue)]) -> JsValue {
    let object = Object::new();
    for (name, value) in fields {
        Reflect::set(&object, &(*name).into(), value).expect("a new object can be set");
    }
    object.into()
}

fn bytes(body: &Bytes) -> JsValue {
    Uint8Array::from(&body[..]).into()
}

/// Answers the requests on one connection.
pub async fn serve(stream: TcpStream, who: JsValue, handler: &Function) {
    let service = service_fn(async |request| {
        let response = respond(request, &who, handler).await.unwrap_or_else(|e| {
            let mut response = Response::new(Full::new(describe(&e).into()));
            *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            response
        });
        Ok::<_, Infallible>(response)
    });
    let conn = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .serve_connection(TokioIo::new(stream), service);
    if let Err(e) = conn.await {
        tracing::debug!(error = %e, "http connection");
    }
}

async fn respond(
    request: Request<Incoming>,
    who: &JsValue,
    handler: &Function,
) -> Result<Response<Full<Bytes>>> {
    let (parts, body) = request.into_parts();
    let host = parts.headers.get(HOST).and_then(|host| host.to_str().ok());
    let path = parts.uri.path_and_query().map_or("/", |path| path.as_str());
    let body = body.collect().await.map_err(error)?.to_bytes();
    let mut request = vec![
        ("method", parts.method.as_str().into()),
        (
            "url",
            format!("http://{}{path}", host.unwrap_or_default()).into(),
        ),
        ("headers", header_pairs(&parts.headers).into()),
    ];
    if !body.is_empty() {
        request.push(("body", bytes(&body)));
    }

    let result = handler.call2(&JsValue::NULL, &object(&request), who)?;
    let result: Message = JsFuture::from(Promise::resolve(&result))
        .await?
        .unchecked_into();
    let (headers, body) = parts_to_send(&result)?;
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::from_u16(result.status()).map_err(error)?;
    *response.headers_mut() = headers;
    Ok(response)
}

/// Makes a request to a tailnet device. Doesn't follow redirects.
pub async fn fetch(node: &Inner, message: Message) -> Result {
    let url: Uri = message.url().parse().map_err(error)?;
    let (Some("http"), Some(authority)) = (url.scheme_str(), url.authority()) else {
        return Err(error("only http:// URLs can be fetched over the tailnet"));
    };
    let address = format!(
        "{}:{}",
        authority.host(),
        authority.port_u16().unwrap_or(80)
    );
    let (headers, body) = parts_to_send(&message)?;
    let mut request = Request::builder()
        .method(message.method().as_str())
        .uri(url.path_and_query().map_or("/", |path| path.as_str()))
        .body(body)
        .map_err(error)?;
    *request.headers_mut() = headers;
    let host = match authority.as_str().rsplit_once('@') {
        Some((_, host)) => host,
        None => authority.as_str(),
    };
    let host = HeaderValue::from_str(host).map_err(error)?;
    request.headers_mut().insert(HOST, host);

    let stream = node.dial(&address).await.map_err(error)?;
    let exchange = async {
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        spawn_local(conn);
        let (parts, body) = sender.send_request(request).await?.into_parts();
        Ok::<_, hyper::Error>((parts, body.collect().await?.to_bytes()))
    };
    let (parts, body) = timeout(FETCH_TIMEOUT, exchange)
        .await
        .map_err(|_| error(format!("fetch {}: timed out", message.url())))?
        .map_err(|e| error(format!("fetch {}: {e}", message.url())))?;
    Ok(object(&[
        ("status", parts.status.as_u16().into()),
        ("headers", header_pairs(&parts.headers).into()),
        ("body", bytes(&body)),
    ]))
}
