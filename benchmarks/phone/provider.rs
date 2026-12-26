//! A synthetic chat completions provider on the loopback interface of a phone. It reads a request without keeping it, so
//! that its own memory does not count, and streams words. The driver of the phone picks the words.
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Default)]
pub struct Reply { pub label: String, pub words: usize, pub delay_ms: u64 }

/// One request, with times by the clock of the device in milliseconds.
#[derive(Clone, Default, Debug)]
pub struct Request { pub at: u64, pub read: u64, pub bytes: usize, pub sent: usize, pub ended: Option<u64>, pub closed: bool }

#[derive(Clone)]
pub struct Provider { pub port: u16, reply: Arc<Mutex<Reply>>, requests: Arc<Mutex<Vec<Request>>> }

pub fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_millis() as u64) }

impl Provider {
    /// `port` 0 takes a free one.
    pub fn start(port: u16) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let provider = Self { port: listener.local_addr()?.port(), reply: Arc::default(), requests: Arc::default() };
        let serving = provider.clone();
        thread::spawn(move || for stream in listener.incoming().flatten() {
            let provider = serving.clone();
            thread::spawn(move || { let _ = provider.answer(stream); });
        });
        Ok(provider)
    }
    /// The answer to the requests from now on.
    pub fn plan(&self, reply: Reply) { *self.reply.lock().unwrap() = reply; }
    pub fn requests(&self) -> Vec<Request> { self.requests.lock().unwrap().clone() }

    fn answer(&self, mut stream: TcpStream) -> std::io::Result<()> {
        let mut head = Vec::new();
        let mut buffer = vec![0; 64 * 1024];
        let end = loop {
            if let Some(end) = head.windows(4).position(|part| part == b"\r\n\r\n") { break end + 4; }
            let read = stream.read(&mut buffer)?;
            if read == 0 || head.len() > 1 << 20 { return Ok(()); }
            head.extend_from_slice(&buffer[..read]);
        };
        let at = now();
        let text = String::from_utf8_lossy(&head[..end]).to_ascii_lowercase();
        let length = text.lines().find_map(|line| line.strip_prefix("content-length:")).and_then(|value| value.trim().parse().ok()).unwrap_or(0usize);
        let mut bytes = head.len() - end;
        while bytes < length {
            let read = stream.read(&mut buffer)?;
            if read == 0 { break; }
            bytes += read;
        }
        let index = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(Request { at, read: now(), bytes, closed: bytes < length, ..Request::default() });
            requests.len() - 1
        };
        if bytes < length { return Ok(()); }
        let note = |change: &dyn Fn(&mut Request)| change(&mut self.requests.lock().unwrap()[index]);
        let reply = self.reply.lock().unwrap().clone();
        stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-store\r\nconnection: close\r\n\r\n")?;
        for word in 0..=reply.words {
            let content = match word { 0 => format!("{} ", reply.label), word if word == reply.words => "end.".to_owned(), word => format!("word{word} ") };
            let event = format!("data: {{\"id\":\"chatcmpl-phone\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"phone-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{content}\"}},\"finish_reason\":null}}]}}\n\n");
            if stream.write_all(event.as_bytes()).and_then(|()| stream.flush()).is_err() {
                note(&|request| { request.closed = true; request.ended = Some(now()); });
                return Ok(());
            }
            note(&|request| request.sent = word + 1);
            thread::sleep(Duration::from_millis(reply.delay_ms));
        }
        let ended = stream.write_all(b"data: {\"id\":\"chatcmpl-phone\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"phone-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n");
        note(&|request| { request.closed = ended.is_err(); request.ended = Some(now()); });
        Ok(())
    }
}
