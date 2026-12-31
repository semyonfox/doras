//! Optional second delivery of small terminal messages on lossy QUIC paths.
//! The ordered stream is always present, including when a copy arrives first.

use std::{collections::VecDeque, time::Duration};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::AsyncRead,
    time::{Instant, sleep},
};
use tokio_util::task::AbortOnDropHandle;

use crate::{
    terminal::{Input, MAX_FRAMES, MAX_REFRESH, Reply},
    wire,
};

const MAX_COPY: usize = 512;

#[derive(Serialize, Deserialize)]
struct CopyFrame<'a> {
    // several views can share a connection
    view: u64,
    // zero only carries a complete display sample. it can never carry input
    index: u64,
    body: &'a [u8],
}

fn packet(view: u64, index: u64, message: &impl Ordered) -> Option<Vec<u8>> {
    let body = postcard::to_stdvec(message).ok()?;
    postcard::to_stdvec(&CopyFrame {
        view,
        index,
        body: &body,
    })
    .ok()
}

// receipts and keepalives never change the PTY or the screen. A missing
// receipt need not hold up the next key. Resizes and control changes do.
pub trait Ordered: Serialize + DeserializeOwned {
    fn ordered(&self) -> bool;
    fn eligible(&self) -> bool;
    fn is_refresh(&self) -> bool {
        false
    }
}

impl Ordered for Input {
    fn ordered(&self) -> bool {
        !matches!(self, Input::Ack { .. } | Input::Ping(_))
    }

    fn eligible(&self) -> bool {
        // a letter already on screen can wait for an ordinary retransmission
        matches!(self, Input::Key(text) if text.data.len() <= 16)
    }
}

impl Ordered for Reply {
    fn ordered(&self) -> bool {
        !matches!(self, Reply::Pong | Reply::Refresh { .. })
    }

    fn eligible(&self) -> bool {
        matches!(self, Reply::Answer(_))
    }

    fn is_refresh(&self) -> bool {
        matches!(self, Reply::Refresh { .. })
    }
}

pub struct Copies {
    connection: Option<quinn::Connection>,
    view: u64,
    index: u64,
    next: Instant,
    pending: Option<AbortOnDropHandle<()>>,
}

pub enum Policy {
    OnLoss,
    Recovering,
}

impl Copies {
    pub fn new(connection: Option<quinn::Connection>, view: u64) -> Self {
        Self {
            connection,
            view,
            index: 0,
            next: Instant::now(),
            pending: None,
        }
    }

    pub fn refresh(&self, message: &Reply) -> bool {
        let Some(conn) = &self.connection else {
            return false;
        };
        message.is_refresh()
            && packet(self.view, 0, message).is_some_and(|bytes| {
                bytes.len() <= MAX_REFRESH && conn.send_datagram(bytes.into()).is_ok()
            })
    }

    pub fn sent(&mut self, message: &impl Ordered, policy: Policy) {
        let Some(conn) = &self.connection else { return };
        if !message.ordered() {
            return;
        }
        self.index += 1;
        if !message.eligible() || Instant::now() < self.next {
            return;
        }
        // a fresh display sample can arrive before QUIC has detected the
        // missing packets on the other direction of the connection
        if matches!(policy, Policy::OnLoss) {
            let path = conn.stats().path;
            // one early loss says little about the link
            if path.rtt < Duration::from_millis(25)
                || path.lost_packets < 3
                || path.lost_packets.saturating_mul(50) < path.sent_packets.max(1)
            {
                return;
            }
        }
        let Some(bytes) = packet(self.view, self.index, message) else {
            return;
        };
        if bytes.len() > MAX_COPY {
            return;
        }
        // leave time for the original to depart, without delaying any new input
        self.next = Instant::now() + Duration::from_millis(24);
        let conn = conn.clone();
        self.pending = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            sleep(Duration::from_millis(12)).await;
            let _ = conn.send_datagram(bytes.into());
        })));
    }
}

#[derive(Default)]
struct Delivery {
    index: u64,
    early: VecDeque<Vec<u8>>,
}

impl Delivery {
    fn copy<T: Ordered>(&mut self, view: u64, packet: &[u8]) -> Option<T> {
        if packet.len() > MAX_REFRESH {
            return None;
        }
        let (frame, rest) = postcard::take_from_bytes::<CopyFrame<'_>>(packet).ok()?;
        if !rest.is_empty() || frame.view != view {
            return None;
        }
        if frame.index == 0 {
            let (message, rest) = postcard::take_from_bytes::<T>(frame.body).ok()?;
            return (rest.is_empty() && message.is_refresh()).then_some(message);
        }
        if packet.len() > MAX_COPY
            || self.early.len() >= MAX_FRAMES
            || frame.index != self.index + 1
        {
            return None;
        }
        let (message, rest) = postcard::take_from_bytes::<T>(frame.body).ok()?;
        if !rest.is_empty() || !message.eligible() {
            return None;
        }
        self.index += 1;
        self.early.push_back(frame.body.to_vec());
        Some(message)
    }

    fn original(&mut self, message: &impl Ordered) -> Result<bool> {
        ensure!(!message.is_refresh(), "unexpected display sample on stream");
        if !message.ordered() {
            return Ok(true);
        }
        if let Some(copy) = self.early.pop_front() {
            ensure!(
                postcard::to_stdvec(message)? == copy,
                "terminal copy disagrees with stream"
            );
            return Ok(false);
        }
        self.index += 1;
        Ok(true)
    }
}

pub trait Destination<T> {
    fn deliver(&mut self, message: T) -> impl Future<Output = Result<()>> + Send;
}

impl Destination<Input> for tokio::net::unix::WriteHalf<'_> {
    async fn deliver(&mut self, message: Input) -> Result<()> {
        wire::send(self, &message).await
    }
}

impl Destination<Reply> for tokio::sync::mpsc::Sender<Reply> {
    async fn deliver(&mut self, message: Reply) -> Result<()> {
        self.send(message)
            .await
            .map_err(|_| anyhow::anyhow!("terminal closed"))
    }
}

pub async fn receive<T: Ordered>(
    reader: &mut (impl AsyncRead + Unpin),
    connection: Option<quinn::Connection>,
    view: u64,
    limit: usize,
    mut output: impl Destination<T>,
) -> Result<()> {
    let mut order = Delivery::default();
    loop {
        // keep a partial stream read alive when a copy arrives mid-frame
        let mut frame = std::pin::pin!(wire::receive::<T>(reader, limit));
        if let Some(conn) = &connection {
            loop {
                tokio::select! {
                    biased;
                    result = &mut frame => {
                        let message = result?;
                        if order.original(&message)? { output.deliver(message).await?; }
                        break;
                    }
                    packet = conn.read_datagram() => {
                        if let Some(message) = order.copy(view, &packet?) {
                            output.deliver(message).await?;
                        }
                    }
                }
            }
        } else {
            let message = frame.await?;
            ensure!(!message.is_refresh(), "unexpected display sample on stream");
            output.deliver(message).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::Text;

    #[test]
    fn only_the_next_key_on_the_same_view_is_delivered_once() {
        let mut order = Delivery::default();
        let key = Input::Key(Text {
            seen: 0,
            data: b"a".to_vec(),
        });
        let body = postcard::to_stdvec(&key).unwrap();
        let view = 1;
        let packet = |index| {
            postcard::to_stdvec(&CopyFrame {
                view,
                index,
                body: &body,
            })
            .unwrap()
        };
        assert!(order.copy::<Input>(2, &packet(1)).is_none());
        assert!(order.copy::<Input>(view, &packet(0)).is_none());
        assert!(order.copy::<Input>(view, &packet(2)).is_none());
        assert!(matches!(
            order.copy::<Input>(view, &packet(1)),
            Some(Input::Key(_))
        ));
        assert!(order.copy::<Input>(view, &packet(1)).is_none());
        assert!(order.original(&Input::Ping(1)).unwrap());
        assert!(!order.original(&key).unwrap());
        assert!(order.original(&Input::Take).unwrap());
        assert!(order.copy::<Input>(view, &packet(2)).is_none());
        assert!(order.copy::<Input>(view, &packet(3)).is_some());
        assert!(order.original(&Input::Detach).is_err());
    }
}
