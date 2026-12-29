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
use js_sys::{Array, Function, Promise, Uint8Array};
use tailscale::netstack::TcpStream;
use tokio::{task::spawn_local, time::timeout};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{Headers, RequestInit, ResponseInit};

use crate::{Result, describe, error, node::Node, resolve};

const FETCH_TIMEOUT: Duration = Duration::from_secs(60);

fn to_js_headers(headers: &HeaderMap) -> Result<Headers> {
    let js = Headers::new()?;
    for (name, value) in headers {
        js.append(name.as_str(), &String::from_utf8_lossy(value.as_bytes()))?;
    }
    Ok(js)
}

/// The headers to send on. Those that are about the connection, which is not the
/// one the message came from, are left out.
fn from_js_headers(js: &Headers) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for pair in js_sys::try_iter(js)?.into_iter().flatten() {
        let pair: Array = pair?.unchecked_into();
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
    Ok(headers)
}

/// Reads the body of a JS `Request` or `Response` from its `arrayBuffer()`.
async fn from_js_body(buffer: Promise) -> Result<Full<Bytes>> {
    let bytes = Uint8Array::new(&JsFuture::from(buffer).await?);
    Ok(Full::new(bytes.to_vec().into()))
}

fn to_js_body(body: &Bytes) -> Option<Uint8Array> {
    (!body.is_empty()).then(|| Uint8Array::from(&body[..]))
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
    let url = format!("http://{}{path}", host.unwrap_or_default());
    let body = body.collect().await.map_err(error)?.to_bytes();
    let init = RequestInit::new();
    init.set_method(parts.method.as_str());
    init.set_headers_headers(&to_js_headers(&parts.headers)?);
    init.set_body_opt_u8_array(to_js_body(&body).as_ref());
    let request = web_sys::Request::new_with_str_and_init(&url, &init)?;

    let result = resolve(handler.call2(&JsValue::NULL, &request, who)?).await?;
    let result: web_sys::Response = result
        .dyn_into()
        .map_err(|_| error("the handler has to return a Response"))?;
    let mut response = Response::new(from_js_body(result.array_buffer()?).await?);
    *response.status_mut() = StatusCode::from_u16(result.status()).map_err(error)?;
    *response.headers_mut() = from_js_headers(&result.headers())?;
    Ok(response)
}

/// Makes a request to a tailnet device, with the arguments of the JS `fetch()`.
/// Doesn't follow redirects.
pub async fn fetch(node: &Node, input: &JsValue, init: &RequestInit) -> Result {
    // `input` may also be a string or a URL. The constructor sorts that out.
    let js = web_sys::Request::new_with_request_and_init(input.unchecked_ref(), init)?;
    let url: Uri = js.url().parse().map_err(error)?;
    let (Some("http"), Some(authority)) = (url.scheme_str(), url.authority()) else {
        return Err(error("only http:// URLs can be fetched over the tailnet"));
    };
    let address = format!(
        "{}:{}",
        authority.host(),
        authority.port_u16().unwrap_or(80)
    );
    let host = match authority.as_str().rsplit_once('@') {
        Some((_, host)) => host,
        None => authority.as_str(),
    };
    let host = HeaderValue::from_str(host).map_err(error)?;
    let mut request = Request::builder()
        .method(js.method().as_str())
        .uri(url.path_and_query().map_or("/", |path| path.as_str()))
        .body(from_js_body(js.array_buffer()?).await?)
        .map_err(error)?;
    *request.headers_mut() = from_js_headers(&js.headers())?;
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
        .map_err(|_| error(format!("fetch {url}: timed out")))?
        .map_err(|e| error(format!("fetch {url}: {e}")))?;
    let init = ResponseInit::new();
    init.set_status(parts.status.as_u16());
    init.set_headers_headers(&to_js_headers(&parts.headers)?);
    let body = to_js_body(&body);
    let response = web_sys::Response::new_with_opt_js_u8_array_and_init(body.as_ref(), &init)?;
    Ok(response.into())
}
