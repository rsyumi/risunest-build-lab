use super::{http, transport, BuildError, Failure, Outcome, OutputSink, Stage, Text, TransportContext, TransportLimits};
use futures::{SinkExt, StreamExt};
use risunest_ir::Value;
use risunest_providers::ooba::legacy::{read_stream_event, StreamEvent, StreamRequest};
use tokio_tungstenite::{
    tungstenite::{protocol::WebSocketConfig, Bytes, Error, Message, Utf8Bytes},
    Connector, MaybeTlsStream, WebSocketStream,
};

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn open(request: &StreamRequest, limits: TransportLimits, context: &TransportContext) -> Result<(Socket, url::Url), Failure> {
    limits.validate()?;
    context.budget.check().map_err(|error| transport::at(Stage::Request, error))?;
    if request.url.len() > limits.max_url_bytes { return Err(Failure::Limit("url-bytes")); }
    if request.body.len() > limits.max_request_bytes { return Err(Failure::Limit("request-body-bytes")); }
    let url = url::Url::parse(&request.url).map_err(|_| Failure::InvalidHost)?;
    if url.host().is_none() || url.fragment().is_some() { return Err(Failure::InvalidHost); }
    if !url.username().is_empty() || url.password().is_some() { return Err(Failure::Userinfo); }
    let failed = || http::diagnostic("network", Stage::Headers, Some("websocket-open"), None, None);
    let connector = match url.scheme() {
        "ws" => Connector::Plain,
        "wss" => crate::platform_tls::websocket_connector().ok_or_else(failed)?,
        _ => return Err(Failure::InvalidHost),
    };
    let config = WebSocketConfig::default()
        .max_message_size(Some(limits.max_line_bytes))
        .max_frame_size(Some(limits.max_line_bytes));
    #[cfg(test)]
    crate::platform_tls::loopback::assert_local(&url);
    // The browser opens this socket directly. Neither HTTP body interceptors nor the buffered headers apply.
    let dial = tokio_tungstenite::connect_async_tls_with_config(url.as_str(), Some(config), false, Some(connector));
    tokio::select! { biased;
        _ = context.cancel.cancelled() => Err(Failure::Cancelled),
        result = dial => result.map(|(socket, _)| (socket, url)).map_err(|_| failed()),
    }
}

async fn stream((mut socket, url): (Socket, url::Url), body: String, limits: TransportLimits, context: &TransportContext,
    delivery: &mut transport::Delivery<'_>) -> Result<(), Failure> {
    let budget = &context.budget;
    let body = Utf8Bytes::from(body);
    let listed = context.remember("native-generation-text-template", &url, || Some(Bytes::from(body.clone()).into()));
    let at = |error| transport::at(Stage::StreamJson, error);
    tokio::select! { biased;
        _ = context.cancel.cancelled() => return Err(Failure::Cancelled),
        sent = socket.send(Message::Text(body)) => sent.map_err(|_| Failure::Network { stage: Stage::Request })?,
    }

    let mut latest = Text::from_str("", budget).map_err(at)?;
    let mut latest_bytes = 0;
    let shown = |latest: &Text| latest.copy(budget).map(Value::Text).map_err(at);
    let (mut seen, mut pending) = (false, false);
    let mut remaining = limits.max_stream_bytes;
    let malformed = || http::diagnostic("decode", Stage::StreamJson, Some("stream-reply"), None, None);
    let result = loop {
        transport::next_read(budget)?;
        let frame = tokio::select! { biased;
            _ = context.cancel.cancelled() => return Err(Failure::Cancelled),
            frame = delivery.read_part(socket.next(), &mut pending, limits, || shown(&latest)) => frame?,
        };
        let Some(frame) = frame else { break Err(Failure::Cancelled) };
        let message = match frame {
            Some(Ok(Message::Text(message))) => message,
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Err(Error::Capacity(_))) => break Err(Failure::Limit("line-bytes")),
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None =>
                break Err(http::diagnostic("network", Stage::Body, Some("stream-closed"), None, None)),
            _ => break Err(malformed()),
        };
        let Some(rest) = remaining.checked_sub(message.len() as u64) else { break Err(Failure::Limit("total-decoded-bytes")) };
        remaining = rest;
        if let Some(listed) = &listed {
            listed.received(message.as_bytes());
            listed.received(b"\n");
        }
        match read_stream_event(message.as_str(), budget) {
            Ok(StreamEvent::Text(delta)) => {
                let (bytes, units) = transport::joined_size(&latest, latest_bytes, Some(&delta), budget)?;
                if units >= limits.max_output_value_units { break Err(Failure::Limit("output-value-units")); }
                if bytes > limits.max_output_bytes { break Err(Failure::Limit("formatted-output-bytes")); }
                latest.append(&delta).map_err(at)?;
                latest_bytes = bytes;
                delivery.stream_updated();
                seen = true;
                if delivery.stream_ready_at().is_some() { pending = true; }
                else { delivery.publish_snapshot(shown(&latest)?, limits, false, false).await?; }
            }
            Ok(StreamEvent::Ignore) => (),
            Ok(StreamEvent::End) => break Ok(()),
            Err(BuildError::Budget(error)) => break Err(at(error)),
            Err(_) => break Err(malformed()),
        }
    };
    if result.is_ok() {
        tokio::select! { biased;
            _ = context.cancel.cancelled() => return Err(Failure::Cancelled),
            _ = socket.close(None) => (),
        }
    }
    drop(socket);
    if let Err(error) = result {
        if !context.cancel.is_cancelled() {
            delivery.settle_stream(pending.then(|| shown(&latest)).transpose()?, limits).await?;
        }
        return Err(error);
    }
    let terminal = if seen { Value::Text(latest) } else { Value::Undefined };
    delivery.publish_snapshot(terminal, limits, false, true).await
}

pub(super) async fn generate(request: Result<StreamRequest, Failure>, limits: TransportLimits, context: &TransportContext,
    sink: &mut dyn OutputSink) -> (Outcome, bool, bool) {
    let mut delivery = transport::Delivery::new(context, sink);
    let request = match request {
        Ok(request) => request,
        Err(failure) => return (delivery.settle(Err(failure)), false, false),
    };
    let socket = match open(&request, limits, context).await {
        Ok(socket) => socket,
        Err(failure) => return (delivery.settle(Err(failure)), false, true),
    };
    // Opening the socket ends the retry window, even if writing the body fails.
    delivery.stream_opened();
    let result = stream(socket, request.body, limits, context, &mut delivery).await;
    (delivery.settle(result), false, false)
}
