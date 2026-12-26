use super::{http, transport, BuildError, Failure, Outcome, OutputSink, Stage, Text, TransportContext, TransportLimits};
use futures::{SinkExt, StreamExt};
use risunest_ir::{Budget, Value};
use risunest_providers::ooba::legacy::{read_stream_event, StreamEvent, StreamRequest};
use tokio_tungstenite::{
    tungstenite::{protocol::WebSocketConfig, Error, Message},
    Connector, MaybeTlsStream, WebSocketStream,
};

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn open(request: &StreamRequest, limits: TransportLimits, context: &TransportContext) -> Result<Socket, Failure> {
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
        result = dial => result.map(|(socket, _)| socket).map_err(|_| failed()),
    }
}

async fn publish(latest: &Text, delivery: &mut transport::Delivery<'_>, limits: TransportLimits, budget: &Budget)
    -> Result<(), Failure> {
    let snapshot = latest.copy(budget).map_err(|error| transport::at(Stage::StreamJson, error))?;
    delivery.publish_snapshot(Value::Text(snapshot), limits, false, false).await
}

async fn stream(mut socket: Socket, body: String, limits: TransportLimits, context: &TransportContext,
    delivery: &mut transport::Delivery<'_>) -> Result<(), Failure> {
    let budget = &context.budget;
    let at = |error| transport::at(Stage::StreamJson, error);
    tokio::select! { biased;
        _ = context.cancel.cancelled() => return Err(Failure::Cancelled),
        sent = socket.send(Message::Text(body.into())) => sent.map_err(|_| Failure::Network { stage: Stage::Request })?,
    }

    let mut latest = Text::from_str("", budget).map_err(at)?;
    let mut latest_bytes = 0;
    let mut seen = false;
    let mut ready: Option<transport::StreamReady> = None;
    let mut remaining = limits.max_stream_bytes;
    let malformed = || http::diagnostic("decode", Stage::StreamJson, Some("stream-reply"), None, None);
    let result = loop {
        transport::next_read(budget)?;
        let frame = tokio::select! { biased;
            _ = context.cancel.cancelled() => return Err(Failure::Cancelled),
            _ = async { match &mut ready { Some(wait) => wait.await, None => std::future::pending().await } } => {
                if delivery.stream_stopping() { break Err(Failure::Cancelled); }
                publish(&latest, delivery, limits, budget).await?;
                ready = if delivery.stream_kept()? { delivery.stream_ready() } else { None };
                continue;
            }
            frame = socket.next() => frame,
        };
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
        match read_stream_event(message.as_str(), budget) {
            Ok(StreamEvent::Text(delta)) => {
                let (bytes, units) = transport::joined_size(&latest, latest_bytes, Some(&delta), budget)?;
                if units >= limits.max_output_value_units { break Err(Failure::Limit("output-value-units")); }
                if bytes > limits.max_output_bytes { break Err(Failure::Limit("formatted-output-bytes")); }
                latest.append(&delta).map_err(at)?;
                latest_bytes = bytes;
                delivery.stream_updated();
                seen = true;
                ready = delivery.stream_ready();
                if ready.is_none() { publish(&latest, delivery, limits, budget).await?; }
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
        if ready.is_some() && !context.cancel.is_cancelled() { publish(&latest, delivery, limits, budget).await?; }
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
