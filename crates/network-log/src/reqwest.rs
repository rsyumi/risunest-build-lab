use crate::{Capture, CaptureGuard, Side, Source};
use ::reqwest::{Body, Client, Request, RequestBuilder, Response};
use http_body::{Body as HttpBody, Frame, SizeHint};
use std::{
    pin::Pin,
    task::{Context, Poll},
};

pub trait RequestBuilderExt {
    fn send_logged<'a>(
        self,
        source: impl Into<Source<'a>> + Send,
    ) -> impl std::future::Future<Output = Result<Response, ::reqwest::Error>> + Send;
}
impl RequestBuilderExt for RequestBuilder {
    async fn send_logged<'a>(self, source: impl Into<Source<'a>> + Send) -> Result<Response, ::reqwest::Error> {
        let source = source.into();
        if !crate::enabled() {
            return self.send().await;
        }
        let (client, request) = self.build_split();
        execute(&client, request?, source).await
    }
}
/// Record only the supplied display URL, method and status when the exchange can echo credentials.
pub async fn execute_metadata<'a>(
    client: &Client,
    request: Request,
    source: impl Into<Source<'a>>,
    display_url: &str,
) -> Result<Response, ::reqwest::Error> {
    if !crate::enabled() {
        return client.execute(request).await;
    }
    let empty = http::HeaderMap::new();
    let capture = crate::begin(source, request.method().as_str(), display_url, &empty);
    match client.execute(request).await {
        Ok(response) => {
            capture.response(response.status().as_u16(), display_url, &empty);
            Ok(observe_response(response, capture, false))
        }
        Err(error) => {
            capture.finish("error");
            Err(error)
        }
    }
}

pub async fn execute<'a>(
    client: &Client,
    mut request: Request,
    source: impl Into<Source<'a>>,
) -> Result<Response, ::reqwest::Error> {
    if !crate::enabled() {
        return client.execute(request).await;
    }
    let capture = crate::begin(
        source,
        request.method().as_str(),
        request.url().as_str(),
        request.headers(),
    );
    if let Some(body) = request.body_mut().take() {
        let body = if let Some(bytes) = body.as_bytes() {
            // Keep reusable bodies reusable, including the client's redirect/retry behavior.
            capture.append(Side::Request, bytes);
            body
        } else {
            Body::wrap(ObservedBody::request(body, capture.0.clone()))
        };
        *request.body_mut() = Some(body);
    }
    match client.execute(request).await {
        Ok(response) => {
            capture.response(
                response.status().as_u16(),
                response.url().as_str(),
                response.headers(),
            );
            Ok(observe_response(response, capture, true))
        }
        Err(error) => {
            capture.finish("error");
            Err(error)
        }
    }
}
fn observe_response(response: Response, capture: CaptureGuard, capture_body: bool) -> Response {
    use ::reqwest::ResponseBuilderExt;
    let url = response.url().clone();
    let response: http::Response<Body> = response.into();
    let (mut parts, body) = response.into_parts();
    // reqwest's inverse conversion does not carry its response URL.
    let url_holder = http::Response::builder().url(url).body(()).unwrap();
    parts
        .extensions
        .extend(url_holder.into_parts().0.extensions);
    let mut observed = ObservedBody::response(body, capture);
    if !capture_body {
        observed.side = None;
    }
    http::Response::from_parts(parts, Body::wrap(observed)).into()
}

pub struct ObservedBody<B: HttpBody + Unpin> {
    inner: B,
    capture: Capture,
    guard: Option<CaptureGuard>,
    side: Option<Side>,
}
impl<B: HttpBody + Unpin> ObservedBody<B> {
    pub fn request(inner: B, capture: Capture) -> Self {
        Self {
            inner,
            capture,
            guard: None,
            side: Some(Side::Request),
        }
    }
    pub fn response(inner: B, guard: CaptureGuard) -> Self {
        Self {
            inner,
            capture: guard.0.clone(),
            guard: Some(guard),
            side: Some(Side::Response),
        }
    }
}
impl<B: HttpBody<Data = bytes::Bytes> + Unpin> HttpBody for ObservedBody<B> {
    type Data = B::Data;
    type Error = B::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let result = Pin::new(&mut self.inner).poll_frame(cx);
        match &result {
            Poll::Ready(Some(Ok(frame))) => {
                if let (Some(side), Some(bytes)) = (self.side, frame.data_ref()) {
                    self.capture.append(side, bytes);
                }
            }
            Poll::Ready(Some(Err(_))) => self.capture.finish("error"),
            _ => {}
        }
        if self.guard.is_some()
            && (matches!(&result, Poll::Ready(None)) || self.inner.is_end_stream())
        {
            self.capture.finish("complete");
        }
        result
    }
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
impl<B: HttpBody + Unpin> Drop for ObservedBody<B> {
    fn drop(&mut self) {
        if self.guard.is_some() && self.inner.is_end_stream() {
            self.capture.finish("complete");
        }
    }
}
