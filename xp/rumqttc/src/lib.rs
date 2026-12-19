//! Just enough MQTT 3.1.1 over TLS for signal.rs, with plain blocking sockets. Same names as the
//! real rumqttc, whose async runtime needs Windows features XP doesn't have.
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub enum QoS {
    AtLeastOnce,
}

pub enum TlsConfiguration {
    Rustls(Arc<rustls::ClientConfig>),
}

pub struct Transport(Arc<rustls::ClientConfig>);

impl Transport {
    pub fn tls_with_config(c: TlsConfiguration) -> Self {
        let TlsConfiguration::Rustls(c) = c;
        Self(c)
    }
}

pub struct MqttOptions {
    id: String,
    host: String,
    port: u16,
    keep_alive: Duration,
    tls: Option<Transport>,
}

impl MqttOptions {
    pub fn new(id: impl Into<String>, host: impl Into<String>, port: u16) -> Self {
        Self { id: id.into(), host: host.into(), port, keep_alive: Duration::from_secs(60), tls: None }
    }
    pub fn set_keep_alive(&mut self, d: Duration) {
        self.keep_alive = d;
    }
    pub fn set_transport(&mut self, t: Transport) {
        self.tls = Some(t);
    }
}

pub struct Publish {
    pub topic: String,
    pub payload: Vec<u8>,
}

pub enum Packet {
    ConnAck(u8),
    Publish(Publish),
    Other(u8),
}

pub enum Event {
    Incoming(Packet),
}

enum Cmd {
    Publish { topic: String, payload: Vec<u8>, retain: bool },
    Subscribe { topic: String },
    Unsubscribe { topic: String },
    Disconnect,
}

#[derive(Clone)]
pub struct Client(SyncSender<Cmd>);

type Sent = Result<(), &'static str>;

impl Client {
    pub fn new(o: MqttOptions, cap: usize) -> (Client, Connection) {
        let (tx, rx) = sync_channel(cap);
        let now = Instant::now();
        (Client(tx), Connection { o, rx, link: None, ready: VecDeque::new(), buf: Vec::new(), pid: 0, sent: now, heard: now, dead: false })
    }
    fn push(&self, c: Cmd) -> Sent {
        self.0.try_send(c).map_err(|e| match e {
            TrySendError::Full(_) => "queue full",
            TrySendError::Disconnected(_) => "disconnected",
        })
    }
    pub fn try_publish(&self, topic: impl Into<String>, _: QoS, retain: bool, payload: impl Into<Vec<u8>>) -> Sent {
        self.push(Cmd::Publish { topic: topic.into(), payload: payload.into(), retain })
    }
    pub fn try_subscribe(&self, topic: impl Into<String>, _: QoS) -> Sent {
        self.push(Cmd::Subscribe { topic: topic.into() })
    }
    pub fn try_unsubscribe(&self, topic: impl Into<String>) -> Sent {
        self.push(Cmd::Unsubscribe { topic: topic.into() })
    }
    pub fn disconnect(&self) -> Sent {
        self.push(Cmd::Disconnect)
    }
}

type Tls = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

pub struct Connection {
    o: MqttOptions,
    rx: Receiver<Cmd>,
    link: Option<Tls>,
    ready: VecDeque<Event>,
    buf: Vec<u8>,
    pid: u16,
    sent: Instant,
    heard: Instant,
    dead: bool,
}

fn string(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn packet(head: u8, body: &[u8]) -> Vec<u8> {
    let mut p = vec![head];
    let mut n = body.len();
    loop {
        let b = (n % 128) as u8;
        n /= 128;
        p.push(if n > 0 { b | 128 } else { b });
        if n == 0 {
            break;
        }
    }
    p.extend_from_slice(body);
    p
}

fn bad(m: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m)
}

/// One whole packet from the front of `buf`: (first byte, body). None = not all here yet.
fn take(buf: &mut Vec<u8>) -> io::Result<Option<(u8, Vec<u8>)>> {
    let (mut n, mut shift, mut i) = (0usize, 0, 1);
    loop {
        let Some(&b) = buf.get(i) else { return Ok(None) };
        n |= ((b & 127) as usize) << shift;
        i += 1;
        if b & 128 == 0 {
            break;
        }
        shift += 7;
        if shift > 21 {
            return Err(bad("bad length"));
        }
    }
    if n > 1 << 20 {
        return Err(bad("packet too big"));
    }
    if buf.len() < i + n {
        return Ok(None);
    }
    let out = (buf[0], buf[i..i + n].to_vec());
    buf.drain(..i + n);
    Ok(Some(out))
}

/// Publish packet -> (message, packet id to acknowledge).
fn publish(head: u8, b: &[u8]) -> Option<(Publish, Option<[u8; 2]>)> {
    let n = u16::from_be_bytes([*b.first()?, *b.get(1)?]) as usize;
    let topic = String::from_utf8(b.get(2..2 + n)?.to_vec()).ok()?;
    let mut i = 2 + n;
    let mut ack = None;
    if head & 0x06 != 0 {
        ack = Some([*b.get(i)?, *b.get(i + 1)?]);
        i += 2;
    }
    Some((Publish { topic, payload: b.get(i..)?.to_vec() }, ack))
}

impl Connection {
    pub fn iter(&mut self) -> Iter<'_> {
        Iter(self)
    }

    fn open(&self) -> io::Result<Tls> {
        let mut last = bad("no address");
        for a in (self.o.host.as_str(), self.o.port).to_socket_addrs()? {
            match self.open_at(a) {
                Ok(t) => return Ok(t),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn open_at(&self, a: std::net::SocketAddr) -> io::Result<Tls> {
        let wait = Duration::from_secs(10);
        let mut s = TcpStream::connect_timeout(&a, wait)?;
        s.set_read_timeout(Some(wait))?;
        s.set_write_timeout(Some(wait))?;
        let _ = s.set_nodelay(true);
        let cfg = self.o.tls.as_ref().ok_or_else(|| bad("no TLS settings"))?.0.clone();
        let name = rustls::pki_types::ServerName::try_from(self.o.host.clone()).map_err(|_| bad("bad host name"))?;
        let mut c = rustls::ClientConnection::new(cfg, name).map_err(io::Error::other)?;
        while c.is_handshaking() {
            c.complete_io(&mut s)?;
        }
        s.set_read_timeout(Some(Duration::from_millis(100)))?;
        let mut t = rustls::StreamOwned::new(c, s);
        let mut b = Vec::new();
        string(&mut b, "MQTT");
        b.extend_from_slice(&[4, 2]); // 3.1.1, clean session
        b.extend_from_slice(&(self.o.keep_alive.as_secs() as u16).to_be_bytes());
        string(&mut b, &self.o.id);
        t.write_all(&packet(0x10, &b))?;
        t.flush()?;
        Ok(t)
    }

    /// Sends what's queued, then waits up to 100 ms for something to arrive. Ok(false) = closed by us.
    fn step(&mut self) -> io::Result<bool> {
        if self.link.is_none() {
            self.link = Some(self.open()?);
            (self.sent, self.heard) = (Instant::now(), Instant::now());
        }
        while let Ok(cmd) = self.rx.try_recv() {
            match cmd {
                // Everything goes out as "at least once"; the sender re-sends what matters itself.
                Cmd::Publish { topic, payload, retain } => {
                    let mut b = Vec::new();
                    string(&mut b, &topic);
                    b.extend_from_slice(&self.next_id());
                    b.extend_from_slice(&payload);
                    self.write(&packet(0x32 | retain as u8, &b))?;
                }
                Cmd::Subscribe { topic } => {
                    let mut b = self.next_id().to_vec();
                    string(&mut b, &topic);
                    b.push(1);
                    self.write(&packet(0x82, &b))?;
                }
                Cmd::Unsubscribe { topic } => {
                    let mut b = self.next_id().to_vec();
                    string(&mut b, &topic);
                    self.write(&packet(0xA2, &b))?;
                }
                Cmd::Disconnect => {
                    self.write(&packet(0xE0, &[]))?;
                    return Ok(false);
                }
            }
        }
        if self.sent.elapsed() > self.o.keep_alive / 2 {
            self.write(&packet(0xC0, &[]))?;
        }
        if self.heard.elapsed() > self.o.keep_alive * 2 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no answer from the broker"));
        }
        let mut tmp = [0u8; 4096];
        match self.link.as_mut().unwrap().read(&mut tmp) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                self.heard = Instant::now();
                self.buf.extend_from_slice(&tmp[..n]);
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => {}
            Err(e) => return Err(e),
        }
        while let Some((head, body)) = take(&mut self.buf)? {
            let p = match head >> 4 {
                2 if body.get(1) == Some(&0) => Packet::ConnAck(0),
                2 => return Err(bad("the broker refused the connection")),
                3 => {
                    let (m, ack) = publish(head, &body).ok_or_else(|| bad("bad message"))?;
                    if let Some(id) = ack {
                        self.write(&packet(0x40, &id))?;
                    }
                    Packet::Publish(m)
                }
                t => Packet::Other(t),
            };
            self.ready.push_back(Event::Incoming(p));
        }
        Ok(true)
    }

    fn next_id(&mut self) -> [u8; 2] {
        self.pid = self.pid.checked_add(1).unwrap_or(1);
        self.pid.to_be_bytes()
    }

    fn write(&mut self, p: &[u8]) -> io::Result<()> {
        self.sent = Instant::now();
        let l = self.link.as_mut().unwrap();
        l.write_all(p)?;
        l.flush()
    }
}

pub struct Iter<'a>(&'a mut Connection);

impl Iterator for Iter<'_> {
    type Item = io::Result<Event>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(e) = self.0.ready.pop_front() {
                return Some(Ok(e));
            }
            if self.0.dead {
                return None;
            }
            match self.0.step() {
                Ok(true) => {}
                Ok(false) => self.0.dead = true,
                Err(e) => {
                    self.0.dead = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets() {
        // A 300-byte body needs a two-byte length; it arrives in two parts.
        let mut body = Vec::new();
        string(&mut body, "a/b");
        body.extend_from_slice(&[0, 7]);
        body.resize(300, 9);
        let p = packet(0x32, &body);
        assert_eq!(p[1..3], [0xAC, 0x02]);
        let mut buf = p[..100].to_vec();
        assert!(take(&mut buf).unwrap().is_none());
        buf.extend_from_slice(&p[100..]);
        buf.push(0xD0); // start of the next packet
        let (h, b) = take(&mut buf).unwrap().unwrap();
        assert_eq!(buf, [0xD0]);
        let (m, ack) = publish(h, &b).unwrap();
        assert_eq!((m.topic.as_str(), m.payload.len(), ack), ("a/b", 293, Some([0, 7])));
        assert!(publish(0x30, &[0, 200, 1]).is_none(), "cut-off message");
    }
}
